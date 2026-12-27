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
| Web search and fetch, on the Claude route | "Tools" |
| Ciel's own tools: delegation, scheduled tasks, preview browser, PR linking | "Tools" |
| The user's own MCP servers | "Tools" |
| Skills and the user's own commands in the composer | "Commands" |
| Remaining plan usage | "Commands", status document |
| Titles, commit messages, PR descriptions, review guides | "Commands", `cielr run` |

Not offered, with the reason:

- **An OS sandbox.** cielR runs tools with the user's rights. Ciel says so where the user picks a mode. The file tools (`read`, `write`, `edit`, `grep`, `find`, `ls`) refuse cielR's own folder (except the thread's own command output, and for `read`, `grep`, `find` and `ls` also that of the threads a fork came from), `~/.claude/.credentials.json`, `$CIELR_CLAUDE_CONFIG_DIR/.credentials.json`, `~/.codex/auth.json` and `$CODEX_HOME/auth.json`, after resolving symlinks. On Linux they also refuse `environ`, `mem` and `cmdline` of every process and thread in `/proc`, which can hold keys and tokens, and every path through a process's own links there, such as `/proc/self/fd/3`, `/proc/self/root` and `/dev/stdin`. `bash` is not confined.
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

Every command except `--version`, `login`, `logout` and `sessions` takes `--route <id>`. Only `acp` works without it.

| Command | Behavior |
|---|---|
| `cielr --version` | Prints `cielr <version>` and exits 0. |
| `cielr acp --route <id>` | An ACP agent on stdio. One process per Ciel provider session. |
| `cielr acp` | The same on the default route, for a user who sets cielR up in another client than Ciel. The default is the route of the last `cielr acp --login <route>`, which `<cielR home>/default-route` holds. Without one it is the first subscription that is signed in, ChatGPT before Claude, and the first prompt of a thread writes that into the file, so a later sign-in to the other one changes nothing. A saved key and one in the environment are never found so, because each request costs money: they need `--login` or `--route`. When no subscription is signed in, it is ChatGPT. |
| `cielr acp --login <route>` | `cielr login <route>`, and makes the route the default. When the route is ready and was not chosen before, it needs no sign-in, so a Claude Code that is signed in already is enough. A thread stays with the route it began on, so a thread of another route opens only in a `cielr acp --route <id>`. |
| `cielr status --json --route <id>` | Prints the status document from cielR's cache. It never starts a process and never calls the network. It answers within 50 ms. |
| `cielr status --json --route <id> --refresh` | Rebuilds the cache first. May start Claude Code and call the network, and may take seconds. Two refreshes at once do the work once. |
| `cielr skills --json --route <id> --cwd <dir>` | Lists the skills and commands a thread in that folder would have. Reads files only. |
| `cielr run --print --route <id> --model <id> [--effort <level>] [--read-only --cwd <dir>]` | Reads the prompt from stdin until it closes, at most 8 MiB. No MCP. The thread's log lives in a folder of the run's own under `<cielR home>/print/`, which the run deletes when it ends. Each start also deletes the folders of runs that were killed, so no `--print` thread can be resumed or listed. Without `--read-only` it makes one model request with no tools and a short system prompt with no instruction files. With it, the model may use the read-only tools in that folder. SIGTERM and SIGINT (Ctrl-C on Windows) stop the turn, and the run exits 1. Before stdin closed there is no turn, and the signal ends the process as usual. A second signal exits 1 at once, without waiting for a token refresh. Prints only the final answer text on stdout and exits 0. Judge a run by its exit code, because stderr can also hold notices of a run that worked, such as one about extra usage. On failure the last message on stderr starts with `cielr run: ` and gives the reason. A wrong command line prints the usage too. The exit code is then 3 when the route or the thread's account is signed out (class `auth`), 2 for a wrong command line or an empty stdin, 1 for anything else. For titles, commit messages and PR descriptions, whose prompts reach 92,000 characters, and for review guides, which need to read the checkout. |
| `cielr run --route <id> --model <id> [--effort <level>] [--read-only] [--cwd <dir>] [--resume <session id>]` | One turn from a terminal, not called by Ciel. It prints the turn's events on stdout, one per line, and keeps the session, which `--resume` continues. `--resume` takes no `--read-only` and no `--cwd`. Every tool runs without a question, as in mode `full`. |
| `cielr sessions delete <id>` | Deletes the session's log, images and command output. Exits 0, or 1 when there is no such session or another process still holds it after 3 s, and 2 for a wrong command line. |
| `cielr login <route>` | Interactive sign-in in a terminal. Not called by Ciel. On the Claude route it is Claude Code's own, `claude auth login`. On a key route it asks for the key without showing it, or reads it from stdin when that is no terminal, and saves it unless the provider refuses it. A restricted OpenAI key needs the permission `api.model.read`. Without it the key is saved, but the route has no model list, so `acp` starts no thread unless an earlier list is in the cache. A key as an argument is a usage error. On the ChatGPT route, `--add` signs in 1 more account, `--list` prints the saved accounts with their numbers, `--use <n>` makes one the account of new threads, and `--sign-out` signs out. |
| `cielr logout <route>` | Deletes the route's saved key. On the ChatGPT route it is `cielr login chatgpt --sign-out`. On the Claude route it is `claude auth logout`, which signs out every program on the machine that uses this Claude Code. |

**Who fills the cache.** `cielr login`, `cielr logout`, `--refresh`, and each `cielr acp` process on the Claude route, which learns the models when it starts Claude Code. On the other routes a `cielr acp` process refreshes it when a thread opens and the list of models is missing, older than 1 day, or from another cielR version ("ACP: config options"). It writes the cache only when the route is `ready` for it, because a key can come from the environment, which another client's process may lack. Nothing else fills it.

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
  "plan": "Claude Max",
  "claudeVersion": "2.1.322",
  "models": [
    {
      "id": "claude-sonnet-5-5",
      "label": "Sonnet 5.5",
      "default": true,
      "contextWindow": 1000000,
      "efforts": ["low", "medium", "high", "xhigh", "max"],
      "defaultEffort": "medium",
      "images": true
    }
  ],
  "usageLimits": {
    "checkedAt": "2026-12-01T11:58:00Z",
    "windows": [
      { "id": "five_hour", "kind": "session", "label": "5 hour limit", "usedPercent": 41, "resetsAt": "2026-12-01T15:00:00Z", "windowDurationMins": 300 }
    ]
  }
}
```

- `name` is always `cielr`. Ciel checks it, so a different program that happens to be found under that name is reported and not run as a harness.
- `wireVersion` is the number in `reference/wire/VERSION`. Ciel knows which one it was built against, and reports the provider as unavailable when the binary it found has another, which can only happen with an override or a development checkout.
- `plan` and `claudeVersion`, only on the Claude route: the name of the account's plan, such as `Claude Max`, and the version of Claude Code. Left out when cielR knows none. Nothing else about the account is in the document or the cache, such as its email address.
- `state`:
  - `ready`.
  - `uninitialized`: no cache yet, or one that another cielR version built. Ciel calls `--refresh` once, and again at most every 5 minutes while the refresh fails and the state stays `uninitialized`. After an update of cielR, `acp` on a native route meanwhile offers the models that the version before had cached, if it cached them with the same fields.
  - `signed_out`: the user must run `cielr login <route>`. `detail` says so. On a key route without a key it names the variable too. When `CIELR_CLAUDE_PATH` or `CIELR_CLAUDE_CONFIG_DIR` is set on the Claude route, or `CIELR_HOME` on another one, the command in `detail` includes them and their values, because the user's terminal lacks them. So does the command in an `auth` error. Ciel calls `--refresh` at most every 30 minutes in this state, because the user may have signed in with Claude Code's own command.
  - `unavailable`: for example Claude Code is missing or older than the oldest supported version, or the account is signed in without plan use. A Claude Code that has an API key is `unavailable` too, because a thread could then cost API money. There a prompt fails with class `auth` and `cielr run` exits 3. `detail` says which. Ciel calls `--refresh` in this state when Ciel starts, when the user opens the provider's settings, and when they press refresh.
  - **Show `detail` as it is** and build no command of your own from the state. When the provider refuses a key from `ANTHROPIC_API_KEY` or `OPENAI_API_KEY`, the state is `signed_out`, but a login does not help, because the variable goes before the saved key. `detail` names the variable then. The `cielr` that is bundled with Ciel may not be on the user's `PATH`.
  - A ChatGPT account without plan use, or one that OpenAI does not serve, is `unavailable` as well, and its prompts fail with class `auth`.
  - The Claude route is also `unavailable` while cielR's own environment has a variable that would send the requests to another account or server: `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_OAUTH_TOKEN`, `ANTHROPIC_BASE_URL`, `ANTHROPIC_FOUNDRY_API_KEY`, `CLAUDE_CODE_EXTRA_BODY`, `CLAUDE_CODE_USE_BEDROCK`, `CLAUDE_CODE_USE_VERTEX` or `CLAUDE_CODE_USE_FOUNDRY`. An empty value counts as unset, and so do `0`, `false`, `no` and `off` for the last 3. A prompt fails with class `claude_unavailable` then.
- A state other than `ready` lists the models of the last good cache, which may be empty. Ciel does not offer them for new threads.
- `--refresh` that cannot learn the route's state, such as a model list it cannot reach or read, prints one line on stderr, prints nothing on stdout, exits 1, and keeps the cache it had. A refresh gives up after 50 s, waits for another refresh included. It then waits up to 5 s more until a token on its way is saved, so it fails after 55 s at the latest, before Ciel's 60 s limit. `cielr login` refreshes the cache of its route after it changes the saved accounts.
- The cache is `<CIELR_HOME>/status/<route>.json`, mode 0600, and `status` reads only that file. A path that is not a regular file, or a file over 1 MiB, counts as no cache. `checkedAt` is left out while the state is `uninitialized`.
- **Model ids are the provider's own full ids**, never an alias. On the Claude route that is Claude Code's `resolvedModel` (`claude-opus-5-5`, not `opus`), so a Claude Code update cannot change what a thread runs. The id of a variant with the long context window ends in `[1m]`. Models that are billed with usage credits are left out. On the ChatGPT route it is the `slug`. Exactly 1 model has `default: true`: on the Claude route the one Claude Code names as its default, else the first, on the ChatGPT route the first model of the provider's list, on the OpenAI key route the newest `sol` model, and on the Anthropic key route the newest `opus` model.
- `plan` is the name of the subscription and `claudeVersion` the version of the Claude Code that built the cache. Both are optional, and only the Claude route has them.
- `defaultEffort` on the Claude route is what Claude Code uses when it gets no thinking level, `medium` in 2.1.322.
- A field cielR does not know is left out, never guessed. Ciel treats a missing `contextWindow` as unknown.
- `usageLimits` follows Ciel's `packages/contracts/src/providerUsageLimits.ts:47-66`. `windows` is empty when cielR knows none. On the Claude route the ids are the ones Ciel's own Claude provider uses: `five_hour`, `seven_day`, and `seven_day_<model>` for a limit of one model. There `kind` is `session` for `five_hour` and `weekly` for the others. Each window has `windowDurationMins`. `acp` on the Claude route updates the state, the context windows and the plan's usage after a turn. A turn tells it only `five_hour` and `seven_day`, so the numbers of a `seven_day_<model>` can be older than `checkedAt` says. The 2 key routes have no `usageLimits`. `externalUsage` is Ciel's `{label, url}` link to the provider's own usage page, set only on the ChatGPT route: `"externalUsage": {"label": "Manage usage", "url": "https://chatgpt.com/settings/usage"}`.

`cielr skills` prints `{"skills": [{"name", "description", "path"}], "commands": [{"name", "description"}]}`. Commands are `compact` and the user's own command files. cielR reads these folders, on every route:

| | Folders, in order |
|---|---|
| Skills | `<CIELR_HOME>/skills`, `~/.claude/skills`, `~/.agents/skills`, `<cwd>/.claude/skills`, `<cwd>/.agents/skills` |
| Commands | `<CIELR_HOME>/commands`, `~/.claude/commands`, `<cwd>/.cielr/commands`, `<cwd>/.claude/commands` |

When 2 of them hold the same name, the earlier folder wins. `CIELR_CLAUDE_CONFIG_DIR` does not move the `~/.claude` ones, and `<cwd>` is the thread's folder, not the root of its repository.

## Environment

- Ciel sets `CIEL_THREAD_ID` and `T3_ACP_MCP_*` on the cielR process. cielR passes them to every command its `bash` tool runs, so a script can reach its own thread. That is Ciel's intent for an ACP agent's shell (`packages/provider-acp/src/server/adapter.ts:1146-1158`). T3 Code sets `T3_ACP_MCP_*` too, and there `bash` commands do not get them. Its tools come over MCP ("The user's MCP servers"), where cielR asks before a call, and T3 Code tells an agent to use the variables only when it lacks those tools. cielR does not pass them to Claude Code or to a model provider, and removes provider keys and sign-in tokens from every child's environment. Those are the names in `secret_env` in `src/proc.rs`: Claude's, OpenAI's and Codex' keys and sign-ins, other tokens of Claude Code, and `ANTHROPIC_CUSTOM_HEADERS`, which can hold an authorization header. Any other variable stays, the user's own cloud credentials such as `AWS_SECRET_ACCESS_KEY` and `AWS_BEARER_TOKEN_BEDROCK` among them.
- **Claude Code gets only some variables.** They are the names in `PASSED_ENV` in `src/engine/claude_code/process.rs`: paths, the locale, the desktop session, certificates, and `HTTP_PROXY`, `HTTPS_PROXY` and `NO_PROXY`. `ALL_PROXY` is not among them. Any other variable set for the Claude route reaches the commands of `bash`, but not Claude Code.
- **A command the agent runs can read the key all the same**, on every route: `bash` has the user's rights, so it can open `auth.json`, and on Linux the environment of the cielR process. What it prints goes to the model and into the session log. Use a separate project key with a spend limit for cielR.
- **Where an instruction, skill or command file may lead.** Such a file can be a link, and what it leads to goes to the provider. None loads that leads to a path the file tools refuse. cielR's own `skills` and `commands` folders and `AGENTS.md` are no such path, nor is `~/.cielr/AGENTS.md` for another `CIELR_HOME`, but a link in place of an `AGENTS.md` is checked like any other. A project's file that leads out of the repository, or out of the thread's folder when that is in none, loads only when the file it leads to has a name that ends in `.md`. So a link into dotfiles works, and one to `~/.ssh/id_ed25519` does not. On Windows its links are followed only to a drive or to the network share the project is on. The user's own global files have no such rule. The home folder does not count as the repository of a thread in a folder below it, and a repository inside one of the user's own folders, such as `~/.claude/skills`, is a project like any other. An instruction file that may not load still hides its folder's `CLAUDE.md`. cielR names the instruction and skill files it left out of a system prompt, at most 20, on stderr and in a `notice` ("A turn").
- `ANTHROPIC_API_KEY` and `OPENAI_API_KEY` supply the key for the 2 key routes. Each goes before the key `cielr login` saved. Set one only on the processes of its own route, since `ANTHROPIC_API_KEY` makes the Claude route `unavailable`.
- `CIELR_HOME` moves cielR's folder from `~/.cielr`. `acp`, `status`, `skills` and `run` of one provider instance must get the same value, and the same route.
- `CIELR_CLAUDE_PATH` and `CIELR_CLAUDE_CONFIG_DIR` set the Claude route's `claude` binary and Claude config folder. They are cielR's only source for both. An empty value counts as unset. Ciel sets them from its `claudePath` and `claudeConfigDir` provider settings on every command when the setting is not empty, the same way as `CIELR_HOME`.
- `CIELR_WEBSOCKET` is `on` or `off`: whether route `chatgpt` sends the requests of a turn over a WebSocket ("WebSocket" in `native-routes.md`). Any other value counts as unset, and then it is off. Nothing on the ACP wire differs.
- On Windows, `bash` runs its commands in Git Bash: the `bash.exe` that `CIELR_BASH_PATH` names, else the one of Git for Windows in its default folders, else of the Git on `PATH`. It never runs the `bash.exe` of WSL. Without a Git Bash every `bash` call fails and says what to install. An empty `CIELR_BASH_PATH` counts as unset, and Ciel need not set it. cielR starts exactly the file it names. cielR sets `PYTHONUTF8=1` for these commands unless its own environment has `PYTHONUTF8` or `PYTHONIOENCODING`.
- **Git's launcher.** The `bin\bash.exe` of Git for Windows only sets `MSYSTEM`, `EXEPATH`, `PATH`, and `HOME` and `PLINK_PROTOCOL` when they are missing, and starts `usr\bin\bash.exe`. cielR sets the same and starts that one itself, once it has seen on this PC that a command gets the same variables and folder both ways. It compares after a turn over ACP that ran a `bash` command, with 6 starts of bash, at most 3 times without a result, and keeps the result in `<CIELR_HOME>/git-bash.json` until the launcher's path, size or time changes. The launcher starts bash until then, after any difference, when Git has an `etc\git-bash.config`, and whenever something is in doubt. The model gets the launcher's path either way.
- The Claude route's status cache records the `claude` path and config folder it was built with. A `status` call with different values reports `uninitialized`. The other routes ignore both.

## ACP: lines, and the end of the process

Each line is 1 JSON-RPC message, in both directions.

- **Long lines.** A line of the client holds at most 32 MiB. 5 images of 5 MiB each are more than that in base64. cielR skips a longer line and fails its request with class `internal`. That error carries the request's id when the line's first 256 bytes hold the whole `id` and the name `method` or `params`, as they do from every client that writes the params last. Otherwise its `id` is `null`. The prompt never reached the thread, so the error has no `kept`.
- **The end.** `cielr acp` ends when stdin closes, on Linux at a SIGTERM, SIGINT or SIGHUP, and when it cannot write a line because the client closed stdout. It cancels every turn and stops every command with everything in its process group. On Linux 2 kinds of process run on: one that left the group, as `setsid` does, and one that a normal command left running with `&` when its shell ended. cielR is gone within 1 s, unless it has to wait for a refresh of the sign-in.
- **Requests right before the end.** cielR still reads every line that came before the end of stdin, except a last one without its line break. A socket, a pipe and Windows behave the same. These requests are answered:
  - `initialize`, and every request that fails at once.
  - A `session/set_config_option`. One for `mode` waits for the log, so it may get no answer.
  - A `session/prompt` of an open session, with `cancelled`.
  - A `session/close`, after its commands ended.

  All of them together get 300 ms. A prompt or a close that is not done by then is answered at that moment, the prompt with `cancelled`. The close gets its normal result if the last sync of the log has ended. If not, it fails with class `internal`, because the log may not be on the disk yet. A slow disk, a log that another process holds or a Claude Code that takes longer to exit can cause that. cielR then ends, which kills what the commands still run. The final updates of the background commands of such a close may not come. A turn that had its whole answer and was only writing its last lines to the log can get `cancelled` this way too. If they still get there, the log holds the whole answer, and the model has it after a `session/resume`. The log may lack a setting changed since the last turn, and `kept` may be `false` for a prompt the log holds.

  A `session/new`, `session/resume` or `session/fork` has to read files first, so most often it gets no answer. So a script such as `printf '<lines>' | cielr acp --route <id>` gets the answer to `initialize` and starts no thread. A script that wants more keeps stdin open until it has read the last answer it needs.

## ACP: initialize

Ciel sends one `initialize` request that carries `protocolVersion: 2` together with the version 1 fields, and tells the generation from the shape of the answer (`packages/effect-acp/src/client.ts:693, 1101`). cielR answers in the version 1 shape with `protocolVersion: 1`, whatever version was asked for. A request before it fails with `-32600`, and so does a second `initialize`, which could change who the client is while threads are open.

| Capability | Value | Effect in Ciel |
|---|---|---|
| `loadSession` | `false` | Ciel reactivates a released thread with `session/resume`. With `loadSession` it would call `session/load`, and cielR would replay the whole thread after every release. Another client gets `true`, but not on the Claude route ("The history for other clients"). |
| `sessionCapabilities.resume`, `.fork`, `.close` | set | |
| `sessionCapabilities.list`, `.delete` | left out | Ciel keeps its own list of threads. Another client gets both. |
| `mcpCapabilities.http` | `true` | Ciel sends its HTTP MCP server. cielR advertises nothing else, because Ciel sends exactly 1 server list: ACP servers when `acp` is true, else HTTP servers, else a stdio bridge. |
| `promptCapabilities.image` | `true` | |
| `promptCapabilities.embeddedContext` | `false`, or `true` for another client on a native route | "ACP: a turn" says how a resource reaches the model. |
| `authMethods` | empty | Ciel's users sign in with `cielr login <route>`. A client with the capability `auth.terminal` gets 1 method of type `terminal`, with `args: ["--login"]`. It adds them to its own arguments, and `cielr acp --route <id> --login` in a terminal does what `cielr login <route>` does. Without `--route` it gets 4, 1 for each route, with `args: ["--login", "<route>"]`. cielR has no `authenticate`. |
| `_meta.cielr.wireVersion` | the number in `reference/wire/VERSION` | An integer, the same as in the status document. It says which contract the running process follows. "Wire fixtures" says when it goes up. |

From `mcpServers`, cielR uses the HTTP servers of Ciel, and the HTTP and stdio servers of any other client ("The user's MCP servers"). It ignores any other kind with a warning on stderr.

- Ciel's server is the one with the name `ciel`, and only its tools run without a question. Every other HTTP server the client sends is treated like one of the user's own: its tools ask in `ask`, are reviewed in `auto` and are refused in `plan`.
- A server with the name `cielr` or `mcp`, or with no name, is left out with a warning on stderr.
- An entry cielR cannot read fails the activation with `-32602`.

cielR sends `compaction_update` only when the client's capabilities include `session.compaction`, a `notice` only with `session.notices`, and asks questions only when they include `elicitation.form`. Ciel advertises all 3 (`packages/provider-acp/src/server/AcpSessionRuntime.ts:1887-1900`, `adapter.ts:3059`).

A client that cannot show something gets it as a paragraph of the answer, an `agent_message_chunk`: a proposed plan without the capability `plan`, a notice without `session.notices`, starting with `[cielR]`, and 1 line at the end of a `/compact` without `session.compaction`.

Methods cielR implements: `initialize`, `session/new`, `session/resume`, `session/fork`, `session/close`, `session/prompt`, `session/cancel`, `session/set_config_option`, and the extensions `_cielr/background_stop` ("Extension: background stop") and `_cielr/prewarm` ("Extension: prewarm"). For other clients than Ciel it also implements `session/list`, `session/delete` and `session/load` ("The history for other clients") and `session/set_mode` ("ACP: config options"), which fail for Ciel with `-32601`. It does not implement `session/set_model`.

## ACP: other clients

cielR works with any ACP client. What a client offers in `initialize` decides what cielR sends it. The other sections describe Ciel, and say where another client gets something else.

**What only Ciel gets.** cielR knows Ciel by the name `ciel` in `clientInfo.name`. Ciel is built from T3 Code and still sends its name, `t3-code`. So a client of that name that does not offer the capability `plan` is Ciel too, because T3 Code offers it and no Ciel does. This decides these things and nothing else. A new entry needs the owner's approval.

- The tools of an MCP server named `ciel` run without a question. cielR leaves out a server of that name that another client sends.
- cielR lists the tools of its MCP servers at the start of a turn and offers them all. Another client's servers are like the ones of the user's own `mcp.json` ("The user's MCP servers").
- A fork that works deletes the newest thread without a prompt. For any other client that thread may be another chat, so it stays.
- Every failed request has the code `-32000` ("ACP: errors").
- A proposed plan comes as `plan_update` although the client does not advertise `plan` ("ACP: plans and todos").
- A question with choices that allows free text has one field and the form's mark `cognition.ai/allowOther` ("ACP: questions").
- The text of a tool's output comes as it is, not as a code block ("ACP: a turn"). T3 Code gets this too, see below.
- A running command sends no output before its end ("ACP: a turn").
- An answer to a form without `_meta.cielr.answer.from` is not the user's ("ACP: questions"). The same goes for T3 Code, see below.
- The form about a project's MCP server offers "Always use it in this project" ("Tools").
- The permission request of a `write` or `edit` has no diff, because Ciel shows the call's `rawInput` ("ACP: modes and permissions").
- `promptCapabilities.embeddedContext` is `false`, because Ciel puts what the user attached into its text.
- These fields are left out: the `name` of a tool call, the `line` of a location, which is where a `read` starts, the `description` of a mode, and the route in `agentInfo.title`.
- An `ask_user` without `elicitation.form` counts as not answered ("ACP: questions").
- An error without an id is answered with `-32600` ("ACP: errors").
- A `usage_update` may have the size 0. Another client gets none before cielR knows the model's window.
- No `usage_update` comes when a thread is opened. Another client gets one ("ACP: sessions"). After a turn that a crash ended, a first turn that was interrupted, or a crash right after a compaction, its `used` is in part cielR's estimate and not the provider's count.
- `session/list`, `session/delete` and `session/load` do not exist, because Ciel keeps its own list and history of threads.
- The mode exists only as a config option. Another client has it as ACP's older session modes too ("ACP: config options"), because some clients, such as Toad, know only those.
- A list of models that changed while a thread is open is not announced, because Ciel reads the list from `cielr status`. cielR takes a model of the new list there, but Ciel checks a choice against the options it got at `session/new`, `session/resume` or `session/fork`, so its user can pick such a model only after the next activation.

**T3 Code** is a client like any other but for the text of a tool's output, which it shows as plain text and not as markdown. So it gets the text as it is. And it drops everything between the answer to a prompt and the next prompt, so there a background command starts no turn ("ACP: background commands"). An error that names `cielr login` also says where to sign in in T3 Code.

An agent can answer a form in T3 Code, with its tool `t3_pending_request`. So an answer that does not say who gave it is not the user's there, as with Ciel. No yes to a project's MCP server could count then, so cielR does not ask for one ("The user's MCP servers").

## ACP: config options

`session/new`, `session/resume` and `session/fork` return `configOptions`. A new session starts in mode `ask`. `session/resume` restores the thread's last model, effort and mode. `session/fork` takes the source's model and effort, and its mode starts at `ask`. They are the ones the source has now, also when they changed after its last turn, or the ones it had at the end of the turn the fork names. A model picked during a turn counts for a fork once that turn ended. A fork of a thread without a finished turn is empty and has the route's default model and effort. A thread that never started a turn has no settings to restore, so set them again after its `session/resume`.

Ciel hears of a change it asked for with `session/set_config_option` in the response only. Another client that changes the mode gets an update too ("Session modes"). cielR sends `config_option_update` only to other clients than Ciel, for a list of models that changed and for a mode set with `session/set_mode`.

**Session modes.** Another client than Ciel also gets the mode as ACP's older session modes: `modes` in the answers to `session/new`, `session/resume`, `session/load` and `session/fork`, with the ids, names and descriptions of the option `mode`. `session/set_mode` sets that option, by the same rules and with the same errors as `session/set_config_option`, and is answered `{}`. Both always show the same mode. When a request changes it, the client gets the update of the way it did not use, right after the answer: `current_mode_update` for a `session/set_config_option`, and `config_option_update` for a `session/set_mode`.

The models come from the route's status cache. On the routes other than `claude`, which has a list of its own:

- A list that another cielR version saved in the same format and with the same fields is used, although `status` reports `uninitialized` for it.
- When that list is from another version or older than 1 day, cielR refreshes it in the background. The open threads take the new list as soon as it is there, and only other clients than Ciel hear of it.
- `session/new` without any list waits for a refresh, at most 10 s. When the route is signed out, it fails with class `auth`. When the provider gives no list for another reason, it fails with class `internal`.

| id | category | Choices | A change takes effect |
|---|---|---|---|
| `model` | `model` | The route's models, in the route's own order | At the next turn |
| `reasoningEffort` | `thought_level` | The efforts of the current model | At the next model request, on route `anthropic` at the next one with a new message from the user. With a model picked during the same turn, at the next turn |
| `mode` | `mode` | `ask`, `auto`, `full`, `plan` | At the next tool call |

- Setting a value the option does not offer fails with JSON-RPC code `-32602`. Ciel treats that code on a model change as a clean refusal that keeps the session (`adapter.ts:355-356, 8396-8398`). Ciel checks the offered values itself first, so in practice this happens only for a custom model id the user configured, which Ciel passes through unchecked (`adapter.ts:8408-8423`).
- A change during a turn is accepted and answered with its effective value.
- **Read all options from each answer.** A change of the model keeps the effort when the new model has it, and else takes that model's default. A model without efforts has no `reasoningEffort` option, and setting one then fails with `-32602`. A thread whose model is no longer in the route's list keeps it, and `model` offers it too.
- A change of the mode is in the thread's log before its answer, also during a turn, so it holds after a crash. When cielR cannot write the log, because the disk is full or another process runs the thread, the answer comes all the same, and the next turn or the close logs the mode. cielR waits 3 seconds for the other process, once for each change and prompt that waits before this one. A thread that never started a turn has no settings in its log.
- `ultra` and `persistent` are Codex's own names, which OpenAI refuses. cielR never offers them. A client that sets one gets `max`, or the model's highest effort when it has no `max`. So does a thread whose log holds one.
- A route may add options of its own, such as a service tier or fast mode, when a live check showed the provider accepts them. Ciel shows any select option an agent advertises (`packages/provider-acp/src/server/sessionConfig.ts:60-110`).

## ACP: sessions

- A session id is a UUID. It stays the same across release and `session/resume`.
- `session/resume` restores the thread without sending any history to the client.
- On the native routes the thread's log is its history, also while the thread is open. When a request finds that the log cannot be read, or that something else cut or changed it, the turn fails with class `internal` and `retryable` false, and no whole request goes out. A compaction and the Auto reviewer read the same log, so a compaction fails the same way, and a call that needs a review asks the user instead. A read of the log or of an image that does not end within the 120 seconds a request has counts as a provider that did not answer in time, with the same retries, and each retry waits for that read to end first. The reads of the log before a request, for a compaction and for the Auto reviewer get as long as all those tries together, and a stop ends the turn meanwhile. On Windows a read waits up to 2 seconds while another program has the log locked, and then fails the same way. Over a WebSocket, a request that sends only new items does not read the old ones. It finds a change of the log by the file's length and times. A change that keeps the length and falls into the same step of the file system's clock as a write of cielR's, some milliseconds on Linux and up to 16 on Windows, or into the moment of that write, is found by the next whole request, and so is a changed image file. At its first prompt a thread takes over what something else wrote to the log since the resume. A log that something else changed or cut after that keeps failing the thread's turns, and the error asks for a resume. cielR writes nothing to a log that something else cut, or whose lines it made longer, so the resume finds what the other program left. After a `session/resume`, also in the same process, the next prompt reads the log as it is then. When a sync of the log failed, an open thread writes nothing more to it until it is closed, also after a resume. When something else only added a line that is no record to the log of an open thread, the thread goes on and writes over that line. When something else replaced the log of an open thread, as editors do when they save, and the new file ends before the thread does, through turns since the save or a cut, the thread goes on as it was and writes to the old file. A new process reads the new one. The next turn says so in a `notice` ("A turn"). On Windows a `session/resume` and a `session/fork` wait up to 2 seconds too while another program has the log locked or open for itself.
- On Linux cielR reads the log and images with `cachestat` and `preadv2` when no filter of system calls is active, which it learns from `Seccomp` in `/proc/self/status`. Behind a filter, such as systemd's `SystemCallFilter=`, it calls neither of them and reads with `read` and `pread64` on another thread, so a filter does not need to allow them.
- **A thread stays in its folder.** `session/resume` ignores its `cwd`. To move a thread to another folder, fork it.
- **Old sessions are deleted.** After `initialize`, at most once a day, cielR deletes the sessions nobody resumed or prompted for 30 days, except one that a process holds. A later `session/resume` or `session/fork` of one fails with `session_missing`.
- **`session/resume` and `session/fork` fail for one reason only: `session_missing`**, when cielR has no readable thread of its route for that id. That includes a log it cannot read, and a fork whose files it cannot write. Ciel answers any failed resume by starting a fresh session and handing the history over as text (`apps/server/src/orchestration-v2/ProviderTurnStartService.ts:1794-1830`), and that is the right recovery for a missing thread and the wrong one for everything else. So `session/resume` and `session/fork` do no work that can fail for another reason: they do not take the session lock, do not check the sign-in, and do not wait for Claude Code. Those happen at the first `session/prompt`, whose failure keeps the thread. `session/new` has no thread to look for, and fails with class `internal` when it has no list of models or cannot write the log. Params that cielR cannot read fail all 3 with `-32602`.
- **Turn ids.** Every `session/update` notification of a turn carries `_meta: {"cielr": {"turnId": "<id>"}}` on the notification's params, next to `sessionId` and `update`. A turn id is a UUID, unique across threads and forks. A turn keeps one id from its first update to its last, across steering prompts. The id names a point in the thread that a fork can start from. A turn that ended because cielR was killed is no such point. On the Claude route neither is a `/compact` that failed, nor a turn that failed before Claude Code took its message. A fork from one of these fails with `session_missing`. An update sent outside any turn, such as `available_commands_update` or an exit update that `session/close` causes, carries no turn id. The answer to each `session/prompt` names its turn too ("A turn").
- `session/fork` follows Ciel's real flow: Ciel starts a **new** cielR process for the fork, calls `session/new` there, may set options, and then calls `session/fork` with the source's id (`ProviderTurnStartService.ts:1029-1046, 1484`, `adapter.ts:8655, 11238`). The source may be open in another cielR process at that moment. So:
  - A fork reads the source's stored thread and does not need the source to be closed or idle.
  - Without `_meta`, the fork holds the source's history up to its last finished turn. With `_meta: {"cielr": {"turnId": "<id>"}}` on the request, it holds the history up to the end of that turn.
  - A fork that works drops the unprompted session that the last `session/new` before it made. Any other session stays, and so does that one when the fork fails.
  - The fork's `cwd` comes from the `session/fork` request and may differ from the source's. The fork then follows the instruction files and skills of its own folder. When that folder is missing, the fork's prompt fails and not the `session/fork`, as the prompt of any thread whose folder is gone.
  - The fork inherits no running command of the source.
  - The fork inherits the rejected calls of the history it holds ("Rejected calls"), and no `allow_always`. A rejected file stays the file at its absolute path, also when the fork's `cwd` differs.
  - The fork knows every file the source changed without a review ("Files changed without a review"), also in turns after the one it starts from, since the files stay as those turns left them.
  - If the fork fails, the source is unchanged.
  - A fork of a fork works, also from a turn the first fork inherited.
- **On the Claude route a fork can start from any turn since the thread's last compaction.** Claude Code forgets message ids from before a compaction. A fork from an older turn fails with `session_missing`, and Ciel then falls back to its own handoff (`ProviderTurnStartService.ts:1498-1512`). While a turn runs that has already compacted, every fork fails this way, also one without `_meta`, until that turn ends. The other routes can fork from any turn.
- **Rollback is a fork.** To roll a thread back to a turn, Ciel forks from that turn and carries on in the fork. See `CIEL-PLAN.md` phase F.
- Every activation (`new`, `resume`, `fork`) carries `mcpServers`. cielR uses the newest URL and headers each time, sends those headers unchanged, and never stores them.
- After the `available_commands_update` of a `session/resume`, `session/load` or `session/fork`, another client than Ciel gets a `usage_update` without `_meta`, with what the thread's last model request or compaction left in the context. When the log has records after that, as after a crash, `used` counts them too, by their length. It does not come when cielR does not know the number: for a thread without such a request, before cielR knows the model's window, and for a `session/resume` of an open thread that another process went on with, or whose log other work holds for more than 0.5 seconds. A `session/load` reads the number from the log. It has none either when the thread was open here and another process compacted it, until a turn after that ends.
- `session/close` stops the thread's model process and its background commands, sends each command's final exit update, then answers the close and releases the session. A turn that still runs is cancelled, and its prompts get their `cancelled` before that. A close of a session that is not open is answered `{}` too, and one that comes while an earlier close still runs waits for the same end of the log. The close fails with class `internal` when cielR could not log how a background command ended, or when a sync of the log, or the removal of a half-written line, failed at any time since the thread was opened. The session is released all the same.

**The history for other clients.** Ciel gets none of these 3 methods.

- `session/list` gives the threads of the process's route that have a message, the one that changed last first, 50 on a page. `cwd` keeps those of exactly that folder, and `cursor` takes the `nextCursor` of the page before. A cursor that is not cielR's fails with `-32602`. `title` is the first line of the first message as the user typed it, at most 80 characters. It is left out when the user typed no text there, also when another agent sent the message. `updatedAt` is when the last turn ended, so opening a thread or changing a setting does not change it. The log of an older cielR does not hold that, so there it is the time of the log's file. After a kill during the last turn it is one of these: the end of the turn before, or the file's time when that turn wrote more than 8 KiB.
- `session/delete` deletes the files of 1 thread, with the rules of `cielr sessions delete`. It fails with class `session_busy` for a thread that is open in this process, and after 3 seconds for one that another process runs. A process that opened the thread and gave it no prompt does not hold it. A thread of another route stays, and so does one whose log cielR cannot read, and the request fails with class `internal`. An id without files is a success, as ACP asks. For one without a log it deletes what an earlier delete that failed left. A delete waits for a load or resume of the thread that came before it, and the other way around. The request names no folder, so the client has to take the id from its list. On the Claude route the transcript stays, which is Claude Code's.
- `session/load` is a `session/resume` that sends the whole thread before its answer, also what lies before a compaction. `cwd` has to be the thread's own folder, by any path that leads there. Else the load fails with `-32602` and names both folders. The updates are the ones of the turns, in the log's order, without `_meta`, and with these differences:
  - Each message of the user comes as `user_message_chunk`s, 1 for each part, with a `messageId` that its parts share. It is what the user typed, or what another agent sent, without the text of a command or a skill. A message for which the client named no text in `_meta.cielr.request` does not come. An image comes as a line of text when it is not a plain file in the thread's own folder, or larger than a prompt's image may be.
  - A tool call comes as its `tool_call` and the update that ends it. There is no `in_progress`, but for a background command. A call that cielR did not survive is `failed`. While another process runs the thread, a call without an end is `in_progress`, and nothing after the load tells how it ends.
  - An `edit` shows only its replacements, in one `diff` with a line `...` between them, and a `write` the whole file with `oldText: null`, because the log does not hold what the file had before.
  - A background command ends without its output.
  - A compaction comes as `completed`, with its summary.
  - Of an answer that broke off or that the user stopped nothing comes, because the log does not hold it. The model does not get it either.
  - There is no `notice`, and no `usage_update` but the one after the answer.
  - The log of an older cielR does not say how a call ended. Such a call gets its output in an update without a `status`, and no diff, todo list or plan. Such a log also does not say what the user typed, so a message comes as the client sent it, without what cielR leaves out for the Auto reviewer ("What the user typed").

  The client gets the next part of the thread once it left at most 256 KiB unread. While a turn or another load of the thread runs in this process, the load fails with class `session_busy` and changes nothing. A prompt that comes during the load starts after it. A `session/cancel` or `session/close` ends the load, also before its first update, and it fails with class `internal` and `retryable: true`. After a cancel the thread may be open.
- On the Claude route `loadSession` is `false` and `session/load` fails with `-32601`. The texts are in Claude Code's own files, whose format is not documented. `session/resume` works there.

**Ciel's instructions, once.** Ciel puts its instruction blocks at the front of a prompt's text when its delivered state differs from the current one: the interaction mode, `hasT3Mcp` or `hasDeviceTools` changed, the session was released, or a compaction completed (`orchestrationInstructions.ts:83-90`, `adapter.ts:2452-2477, 9356-9408`). It sends its runtime instructions, in a content block of their own, when their text changed or a compaction completed. Today it records both as delivered only when the prompt ends without `cancelled`, `refusal` or an error (`adapter.ts:9524-9531`). Its cielR flavor records them as delivered exactly when the answer says `kept: true` ("A turn"). cielR removes the repeats before a prompt reaches the model:

- **Leading tagged blocks.** In a text content block, these are the `<name>...</name>` blocks at its start, where `name` matches `[A-Za-z_][A-Za-z0-9_-]*`, each block ends at the first `</name>` after its start, and only whitespace comes before and between them. Parsing stops at the first text that is not such a block.
- **Candidates.** The leading tagged blocks of each text content block, except the last tagged block of that content block, that are at least 1 KiB long, tags included. Short tagged text a user types is never touched.
- A candidate is dropped when it exactly equals the latest held block with the same name. A block is held when it is in a kept message since the thread's last compaction, or in the tail that compaction kept. A thread that holds a block of that name with other text, or none, keeps the candidate. So a switch from Ciel's plan mode back to default mode keeps the default-mode block, although the thread held it earlier. On the Claude route a repeat can still reach the model when a compaction is near, while a tool runs, and after cielR recovered the thread.
- The check runs after any compaction that precedes the request, so it sees what the compacted thread holds.
- The check and the held blocks use each text content block as Ciel sent it, before a skill or user command in it runs ("Other text that starts with `/` or `$`"). So a loaded skill or a command's template is never dropped or held.
- The last tagged block of a content block is never dropped. That is Ciel's `<user_request>`, Ciel's runtime instructions (`runtimeInstructions.ts:38-50`), or an app context block, which Ciel sends as a text content block of its own (`adapter.ts:177-179, 9396-9403`). So a request the user repeats word for word reaches the model.
- The repeat check knows no tag names. It reads a block's name only to compare the block with earlier blocks of that name.

## ACP: a turn

`session/prompt` content may hold text, images, resource links and, from other clients than Ciel, resources. A resource link reaches the model as text: the path of a `file` address, with its `#` part, or the URI of any other. The text of a resource comes in a block `<attached_resource uri="...">`, cut to 64 KiB, and a resource without text is like a link. On the native routes neither counts as what the user typed. On the Claude route every resource is like a link, also one with text, because Claude Code's safety check cannot tell attached text from the user's own ("Auto on the Claude route"). A prompt of attachments alone counts as sent by the user. A steering prompt may hold images too.

| Update | When |
|---|---|
| `agent_message_chunk`, `agent_thought_chunk` | As text and thinking stream. On the Responses routes, text that arrived together is joined, and so is thinking. How many chunks that makes can change, so a client must not rely on it. |
| `user_message_chunk` | Only during `session/load`. |
| `tool_call` | When a tool call starts: `toolCallId` (stable for the call's life), `title`, `kind`, `status`, `locations`, `rawInput`. |
| `tool_call_update` | Status changes, `content` and `rawOutput`. |
| `usage_update` | When each model request's stream ends, before any tool of that response runs, and as the turn end marker below. `used` is the tokens in the context window after the request, so after a compaction's summary request it is the size of the compacted context. `size` is the model's window, or 0 when cielR does not know it. No cost. The Auto reviewer's requests send none. |
| `config_option_update` | See above. |
| `compaction_update` | `{"sessionUpdate": "compaction_update", "compactionId": "<id>", "status": "in_progress"}`, then the same id with `completed`, `failed` or `cancelled`. `summary` is an optional list of content blocks and `error` an optional text. Sent for every compaction, automatic ones too. Ciel resends its own instructions only after it sees `completed` (`adapter.ts:2452-2477, 7386-7391`). |
| `notice` | Something the user has to know: `{"sessionUpdate": "notice", "severity": "warning", "title": "<text>", "description": "<text>"}`, the shape Ciel reads (`packages/effect-acp/src/client.ts:36-44`). On the Claude route one says that the turn is billed as extra usage because the plan's limit is reached, once per thread and window of the limit. On every route one names the instruction and skill files that were left out because of where they lead ("Environment"), each file once per thread. On the native routes one says that something else deleted or replaced the log of the open thread, so that what comes after it cannot be saved. |
| `plan`, `plan_update` | The todo list and a proposed plan, see "Plans and todos". |
| `available_commands_update` | Once per activation: the thread's skills and commands. |

On the Claude route, when the connection breaks in the middle of a text, the model answers again. The client then has the unfinished text and the new one, and no update says that the first one was dropped.

The answer to `session/prompt` carries the stop reason, `usage` and `kept`. `usage` is summed over model requests: `totalTokens`, `inputTokens` (cached reads included), `cachedReadTokens`, `outputTokens` (thought tokens included) and `thoughtTokens`. Each answer counts only the requests since the previous answer of the same turn, or since the turn's start, because Ciel adds up the answers of a steered turn (`addAcpUsage`, `adapter.ts:359-379`). A compaction's summary request counts. When cielR sent a request more than once, only the attempt that finished counts, although the provider can bill the others too. The Auto reviewer's requests do not. An error answer has no `usage`, and a wake turn that no prompt joined has no answer, so nothing reports the sums of those.

**Kept prompts.** Every answer to `session/prompt` says whether the prompt's message is now in the model's history: `_meta: {"cielr": {"kept": <bool>}}` on a result, `"kept": <bool>` in the error's `data`. A message is kept once it is in the model's history. On routes `chatgpt` and `openai` that is when the model's answer to the request it went in began. It begins with the model's first item, also when that is thinking the client is shown nothing of. On route `anthropic` it is when that answer ended without a refusal, or failed or was interrupted after it began. An answer there with a tool call that does not fit the tool's schema does not count: cielR asks once more, and what comes of that request decides. When the second answer has such a call too, the turn fails and the message is kept. On these 3 routes cielR writes the message to the log when the answer ends, fails or is interrupted. On `chatgpt` and `openai` it writes it earlier when a later prompt steers the turn, as soon as both the answer began and that prompt came. On them no answer to a prompt says `kept: true` before the message is written to the log. So a message the client knows to be kept, also one of a prompt answered early by a steer, survives a crash or a kill of cielR. It survives a power cut once the log was synced, which happens before a tool call that is not read-only runs and at the end of the turn, so a power cut before that can lose it. When the message cannot be written, its prompt fails with `kept: false`. So does one whose message goes in the log with the turn's last answer when the sync of the two fails, although the log may hold the message. On the Claude route it is when Claude Code accepted it, and it stays kept when the model request then fails or is cancelled. A prompt is not kept, and leaves no trace in the history, when it fails because of its own content (a context overflow the prompt itself causes, an image that is too large), or before the model got it (`claude_unavailable` at the start, `auth`, `session_busy`, a `usage_limit`, `rate_limit` or `overloaded` refusal before the model's answer began, a cancel before the model's answer began). On route `anthropic` it is also not kept when the model refuses it, which can come at the end of the answer, because a later request with it would be refused too. A `/compact` prompt adds no message and is not kept. "Held" in "Ciel's instructions, once" means "in a kept message".

What this means for a client:

- A failed prompt whose `data` has no `kept` is not kept.
- The refusals and failures listed above are those of the native routes. On the Claude route a prompt that Claude Code accepted stays kept, also when it was refused or too large.
- A prompt that joined a turn but never reached the model is answered with that turn's own result at its end, such as `end_turn`, with `kept: false`.

**Turn end.** The last update of every turn is a `usage_update` whose `_meta.cielr` carries `"turnEnd": true`, and no other update carries it. A turn runs from its first update to its last: a prompt's turn with every steering prompt that joined it, or a wake turn. When the turn's last step was a model request, that request's `usage_update` carries the marker. Otherwise cielR sends one more `usage_update` with the same `used` and `size`. The marker comes before the answer to the turn's last open prompt. A prompt answered early by a steer needs no `usage_update` of its own. A prompt answered as a failure or a cancel before any update of its turn was sent sends none, unless an earlier answer named the turn. Ciel settles a wake run, which has no prompt answer, on the marker.

**A failed wake turn.** The marker of a wake turn that failed says why, next to `turnEnd`: `"error": {"class": "<class>", "message": "<text>", "retryable": <bool>, "resetAt": "<ISO 8601 time, optional>"}`, with the values of "ACP: errors". Such a turn always sends its marker, also when it failed before any other update. A wake turn that ended well or was cancelled has no `error`, and neither has a prompt's turn, whose answer holds the failure. When a prompt joined the wake turn, the marker has the `error` and the prompt gets its error answer too. In every wake turn the last `usage_update` waits until the turn is over, because the turn can still fail while cielR writes its log.

**The prompt's turn.** Every answer to `session/prompt` names the turn the prompt started or joined, with the id that turn's updates carry: `"turnId": "<id>"` in `_meta.cielr` next to `kept` on a result, and next to `kept` in the error's `data`. A turn that sends no update and that no answer named has no id on the wire. Ciel tells its prompt's turn from a wake turn by this id.

- A prompt that arrives while no turn runs starts a turn, and its answer names it.
- A steering prompt joins the running turn, a wake turn included. The prompt it answers early and the steering prompt both name that turn. When 2 steering prompts join one turn, every answer of that turn carries the same id.
- A prompt joins a turn only when cielR reads it before it sends that turn's `turnEnd` marker. A prompt cielR reads after the marker starts the next turn, with a new id, even when Ciel sent it before the marker reached it. Ciel learns which from the id.
- A prompt answered early by a steer names the turn even when its answer comes before the turn's first update.
- Once an answer names a turn, the turn ends with its `turnEnd` marker even if it then fails or is cancelled before any other update, and every later answer of the turn names it.
- A prompt answered `cancelled` names its turn like any other.
- A prompt that fails or is cancelled before any update of its turn was sent, and whose turn no earlier answer named, carries no `turnId`. Every update before or after its answer belongs to another turn, such as a wake turn.

**Tool calls.** `tool_call` has status `pending`. When the tool starts running, after any permission, cielR sends a `tool_call_update` with `in_progress`, for every tool. For a `bash` call with `background: true` it says that the command started. One more update then ends the call with `completed` or `failed`. A call that never runs (rejected, refused in plan mode, cancelled while it waited) goes from `pending` to `failed`.

| Tool | `kind` | `locations` |
|---|---|---|
| `read` | `read` | the absolute path |
| `bash_output` | `read` | none |
| `grep`, `find`, `ls` | `search` | the absolute path searched |
| `write`, `edit` | `edit` | the absolute path |
| `bash`, `bash_stop` | `execute` | none |
| `ask_user`, `todo_write`, `propose_plan` | `think` | none |
| Web search and fetch, on the Claude route | `fetch` | none |
| Claude Code's `ToolSearch`, which loads tools on the Claude route and never asks | `other` | none |
| MCP tools | `other` | none |

Ciel's approval policy treats only `edit`, `delete` and `move` as file changes (`packages/provider-acp/src/server/clientPolicy.ts:187`), which is why `write` reports `edit`.

- `rawInput` is the model's input in the tool shapes of `PLAN.md` phase 1. For `edit` that is `{"path", "edits": [{"oldText", "newText"}]}`. cielR parses the arguments once, and the title, `rawInput`, the review and the run all use the result. So a field the tool does not know is in none of them. An `edit` whose list starts in a string, `{"path", "edits": "[{\"oldText\">old", "newText": "new"}`, is a known mistake of Haiku 5.5, and cielR reads it as the 1 replacement it means. It does not when a quote or bracket of the list may be in one of the texts: when only one of them starts with a quote, when they end in different quotes, brackets or commas, or when one names `"oldText"` or `"newText"`. Arguments the tool cannot read, such as ones that are not a JSON object, fail the call before anyone is asked. The `rawInput` of such a call is what the model sent, as a string when it is not JSON.
- On the native routes a model request goes out once every line before it is written, so the client hears how a tool call ended before the provider does. A line counts as written once the pipe or socket to the client has it, and the lines of all sessions of the process count. A client that stopped reading holds it up by at most 100 ms.
- On the native routes a `write` or `edit` starts once the client left at most 256 KiB of cielR's lines unread, or after 1 s. A cancel ends the wait. These 2 waits only delay a turn. Nothing limits how much a client can leave unread, and cielR holds it in memory.
- For another client than Ciel, a `tool_call_update` with only `content` shows what a running `bash` call printed: the last 2 KiB as text, from the start of a line. It comes 1 s after the start at the earliest, then at most once per second, and only when the command printed something new. As ACP has it, each `content` replaces the one before, and the call's end replaces the last. None comes after the end, and none while the client has unread lines. A background command sends none.
- A `write` or `edit` ends with a `diff` content that holds the file's full old and new text, as ACP defines it, with `oldText: null` for a new file.
- A `bash` call ends with its output as text `content` and `rawOutput: {"exitCode": <n or null>}`, plus `"outputPath": "<file>"` only when the result was cut and cielR could make the file. `exitCode` is `null` when cielR killed the command for a timeout or a cancel, or a signal ended the shell. The call is `completed` for code 0 and `failed` otherwise. A background `bash` has the shapes of "Background commands".
- For another client than Ciel, the text of a tool's output in `content` is a code block, whose fence is longer than each run of backticks in the output, because such a client shows it as markdown.
- A process that a `bash` command leaves running with `&` ends on Windows once the call returns, and on Linux runs on until it next writes to the call's closed output.
- A `bash` call can be `failed` with `exitCode` 0: its shell ended well, and a cancel came while cielR still read the output of a process it left running.
- **A `diff` is for showing a change, not for undoing it.** An `edit` leaves a byte order mark out of both texts. A `write` over a file that is not UTF-8 shows its old text with replacement characters. `oldText` is also `null` for an old file that cielR could not read.

Stop reasons: `end_turn`, `cancelled`, `max_tokens`, `refusal`.

**Steering.** A second `session/prompt` during a turn is a steering message. cielR answers the running prompt with `end_turn` as soon as its message is kept, which is at once when it already is, and carries the turn on under the new prompt, leaving running tools alone. The new prompt is answered when the turn ends. Every prompt is answered exactly once. A prompt that comes once cielR has begun to write the turn's last answer to the log starts the next turn. This is what Ciel's `steersWithPrompt` expects (`adapter.ts:620-626`). "ACP: limits" says how many can wait.

**Compaction on request.** A prompt whose trimmed text is `/compact`, or `/compact` followed by whitespace and instructions, with no attachments and no other text block, asks for a compaction. With more it is plain text. Ciel reads the same pattern (`adapter.ts:1018-1021`). Ciel's own compact action sends bare `/compact` (`adapter.ts:10586-10592`). The form with instructions is for any client. On the native routes it also takes the images out of tool results, so it helps a thread whose requests fail because of one.

A `/compact` never joins a running turn. It waits for that turn to end, so it does not answer the running prompt early, and it starts a turn of its own. A prompt that comes after it waits too, and runs in the next turn. A `session/cancel` answers all of them with `cancelled`.

A compaction that fails also fails its prompt, and the prompt's answer is what ends it, since there may be no `compaction_update`:

- With nothing to compact, the class is `internal` and the message "The thread has nothing to compact yet."
- When the request for the summary fails, the prompt gets the class of that failure, such as `usage_limit`.
- On the Claude route, when Claude Code has lost the thread, the message is "Send a message first, then compact it."

**Other text that starts with `/` or `$`.** `/<name>` or `$<name>` where a skill or a user command has that name runs it. Anything else reaches the model as plain text. A user command's template, without its frontmatter, replaces the prompt's text, with every `$ARGUMENTS` replaced by the text after the name, or that text appended after `ARGUMENTS: ` when the template has no `$ARGUMENTS`. A skill's `SKILL.md`, without its frontmatter, replaces the name, in a `<skill name="<name>" path="<file>">` tag followed by the text after the name. When the template is empty, or filling it gives empty text, the prompt reaches the model as plain text. A user command wins over a skill of the same name. "Commands" lists the folders and says which one wins. A skill or command name holds only ASCII letters, digits, `.`, `_`, `:` and `-`. Other names, and the name `compact`, are left out, so `/compact` is always the built-in and `$compact` is plain text.

**Commands inside wrapped prompts.** Ciel sends a `/` prompt as it is, but wraps a `$<name>` prompt in its instruction blocks and puts app context blocks before it (`orchestrationInstructions.ts:83, 104`, `adapter.ts:9396-9403`). cielR reads a command from the first text content block that, as sent, is not exactly 1 tagged block. After it removes dropped blocks, if no text follows that block's leading tagged blocks and the last of them has trimmed inner text that starts with `/<name>` or `$<name>` naming a skill or user command, that inner text is the command, and the blocks before it stay in the message. A block with no leading tagged blocks is read whole, as above. `/compact` is found the same way if Ciel ever wraps it.

**Cancel.** On `session/cancel` cielR interrupts the model request, stops the tools the turn is running, treats every waiting permission request and question as cancelled, and answers the prompt with `cancelled`. Background commands keep running. A prompt sent after the `session/cancel` starts a turn of its own, also when cielR reads it before it answered the cancelled one.

- A permission request answered `cancelled` ends the turn the same way. Ciel answers a waiting permission request `cancelled` and sends `session/cancel` (`adapter.ts:10972, 11001`) from different fibers, so either may arrive first.
- An answer to a request cielR already treated as cancelled is ignored. That includes Ciel's answer to a permission request or a question that arrives after the `session/cancel`, which already settled the request, also when both come at the same moment. An answer to a permission request that came before the `session/cancel` still counts for later calls: an `allow_always` covers them and a rejection is remembered. The call itself does not run. A `session/cancel` that arrives while no turn runs does nothing, unless a background command ended and cielR is about to start a turn for it ("Background commands").
- A form answered `cancel` does not end the turn. Ciel sends `cancel` for a form the user dismissed (`adapter.ts:7866-7870, 11082`).
- **Stop during a question.** Ciel's Stop answers a waiting form `cancel` and then sends `session/cancel` (`adapter.ts:6941-6944, 7895`). The form's `cancel` ends `ask_user` as unanswered, and the `session/cancel` interrupts the model request that follows it. No tool from that request runs. The 2 may arrive in either order. When `session/cancel` arrives first, it ends `ask_user` as unanswered with the same `completed` update, and the form's later `cancel` is ignored.

## ACP: modes and permissions

cielR has no sandbox. A tool runs with the rights of the user who started cielR.

| cielR mode | Behavior |
|---|---|
| `full` | Every tool runs. cielR asks for no permission. It still asks whether to use a project's MCP server ("Tools"). |
| `ask` | cielR sends `session/request_permission` before every `bash`, `bash_stop`, `write` and `edit` call and before every call to a user MCP server, with the tool call's `kind` and `locations` and the options `allow_once`, `allow_always` and `reject_once`. The read-only tools, web search, web fetches, `mcp.find_tools`, and Ciel's own MCP tools do not ask. So the model can open any web address without a question, in `plan` as well. A rejected call reaches the model as a failed tool result. |
| `auto` | A reviewer decides, see below. cielR sends `session/request_permission` only for a call the reviewer did not approve, one the user rejected before ("Rejected calls"), and one that always goes to the user. |
| `plan` | `write`, `edit`, `bash` with `background`, `bash_stop`, user MCP tools and `mcp.find_tools` are refused without asking. That holds too when the user allows such a call after switching to `plan` while its request was open. `bash` asks, as in `ask`. A web fetch of Claude Code's runs, unless its review in `auto` was not over at the switch. Then it is refused. `propose_plan` works only in this mode. The model has it in every mode, because a thread's tool list is fixed at its first prompt, and a call in another mode fails. |

**The change in the request.** Other clients than Ciel may not show `rawInput`, so for them the `toolCall` of the request for a `write` or `edit` also has `content`: one `diff` of the whole file. It is never more than one, because some clients show only the first. A file over 256 KiB, one that is no text and a private one ("Environment") are not shown. Then the `oldText` of a `write` is `null`, and a text says that the file is there. The `diff` of an `edit` then holds only its replacements, with a line `...` between them, and a text says so. The one of an `edit` that does not fit the file, or whose file is not there, holds the replacements without that text.

**`allow_always`** lasts until the session is released. A resumed session and a fork start without any. A `session/resume` of a session that is still open in the process ends them too. For `bash` it covers the same command text. For `write` and `edit` it depends on the mode the user gave it in and on the file, with every symlink in its path resolved at each write:

- In `auto` it covers only the same resolved path.
- In `ask`, for a file inside the workspace with no hidden folder or dotfile in its path, it covers every such file. For any other file it covers only that resolved path.
- After a mode change it covers what both modes give. So one given in `ask` covers only the file itself in `auto`, and one given in `auto` covers only the file itself in `ask`.

For `bash` it covers the command with the files it names as they were when the user answered. It ends when a later `write` or `edit` changes such a file without the user's approval of that very call. A file that a command changes does not end it:

- In `auto` every such change counts. The command goes to the reviewer, and runs without a question when the reviewer allows it.
- In the other modes a change does not count when an `allow_always` covered the `write` or `edit`. So a user who allows edits and a test command for the session is not asked again while the agent edits and tests. A change made in `auto` or `full` counts, and the command asks the user.
- A change that a review judged safe to run counts as seen in every mode, also when the review was for another command, since the reviewer names the files it judged and not only the command. So the `allow_always` covers the command again, in `ask` too.
- The title of the request then has ` ("<path>" changed since you allowed this command)` after the call's title. A new `allow_always` covers this command again with the files as they are, and no other command. An `allow_once` lets it run this time.
- A command names a file when the file's name is anywhere in its text, or when a word of it, or the end of a word after a `/`, leads to the file from the working directory, symlinks followed. A command that does neither, such as `make` for a `Makefile` or `sh a*.sh`, stays covered.

For a tool of one of the user's MCP servers it covers that tool with any arguments, and no other tool of the server. In `ask` the option's name says so: `Allow this tool with any input for this session`. It ends when the server's entry or the tool's definition changes, and when the server stops listing the tool. It stays ended when the old definition or the tool comes back:

- It counts in `ask` only, and only when cielR asked in `ask`. In `auto` every call is still reviewed, because the user did not see its arguments, and the user is asked when the reviewer does not approve it. An `allow_always` there lets only that call run, since the option's name does not say that it covers any input.
- cielR sees a new definition when it lists the server's tools, at a search or when a stdio server starts. When the start for a covered call shows a new definition of its tool, or no longer lists it, the call fails unsent, and the next one asks.

For these calls an `allow_always` lets only that one call run, and the next one asks again: a `bash_stop`, a web fetch, and a tool of any HTTP server the client sent other than Ciel's. It still ends an earlier rejection of the same call.

**Rejected calls.** When a call the user rejected comes back in the session, cielR asks the user again in `ask` and `auto`, without a review, also when a wider `allow_always` covers it. Only in `auto` it asks again about a web fetch, which runs in `ask` and `plan`. The same call means the same command text for `bash` and the same resolved path for `write` and `edit`. For any other tool it means the same tool with the same arguments. Rejections are in the session log, so they last through a release and resume, a compaction and a fork. An `allow_always` for the call itself ends the rejection for good, also after a resume, where the call is then handled like a new one. An `allow_once` for it does not end the rejection, so the same call asks the user again, but the reviewer is no longer told that the user rejected it. A refusal by the mode is not a rejection, and neither is a permission request that the client answers with an error or in a form cielR cannot read. Such a call fails.

**Where a file change lands.** The title of a `write` or `edit` request ends with ` (outside the project)` or ` (a hidden path)` when that is where the file is. When a symlink or `..` leads there, it is ` (resolves to "<path>", outside the project)`. cielR resolves the path again once the call is approved. When it leads elsewhere by then, the call fails. A `write` or `edit` also fails, before anyone is asked, when its path is longer than 4,095 bytes or goes through more than 40 symlinks.

**Auto.** Ciel's Auto mode "uses the provider's automatic review to approve routine actions and ask about others" (`docs/user/permission-modes.md`). On cielR:

- These run without review: the read-only tools, `todo_write`, `ask_user`, `propose_plan`, `mcp.find_tools`, Ciel's own MCP tools, and a `write` or `edit` of a file inside the workspace whose path has no hidden folder or dotfile in it, unless a background command runs that may load the file later, see below.
- Everything else is reviewed before it runs: `bash`, `bash_stop`, file changes outside the workspace or to hidden paths, web fetches, and user MCP tools.
- **Commands that hand out access to the user's Ciel** always go to the user, without a review, with the reason `It gives access to your Ciel, which only you can allow.`: `ciel pair`, `ciel serve`, which prints a pairing code when it starts, `ciel auth session issue` and `ciel auth pairing create`, also through a path to the binary, `npx ciel@latest`, `$CIEL`, or `node … bin.ts` (not for `serve`). An `allow_always` for the same command text still covers one. Like every rule on a command's text, this misses a command that hides what it runs, such as one that calls a copy of the binary with another name, and a call of an MCP tool that runs commands. The reviewer judges those. It holds on the native routes only.
- An approved call runs at once, unless the mode changed while the review ran. Then the new mode decides. A steering message that arrives while a review runs starts the review over with that message in it. That counts from the moment cielR reads the `session/prompt`. A call the reviewer did not approve goes to the user as a `session/request_permission` whose `toolCall.title` is the call's title followed by ` (not approved by the reviewer: <reason>)`. The reason is 1 line of at most 300 characters, with escapes for characters that hide or turn text. If the user rejects it, the model gets a failed result with that reason.
- The reviewer always sees the whole action. When its arguments, as indented JSON, are longer than 6,000 characters, cielR sends no review request and the call goes straight to the user, with the reason `The action is too long to review`. A change of an ordinary project file that is reviewed only because of a background command may have 40,000.
- **Files changed without a review.** A `write` or `edit` that ran without a review and without the user's approval of that very call counts, in every mode, also one an earlier `allow_always` covered. The review of the next command or MCP call shows the reviewer these files as they are on disk. The reviewer blocks a call that may run a file with harmful code, and judges a call that only lists, reads or stages files by itself. It also judges each shown file alone. Of the files it would let a command run, the ones whose changes it saw completely count as seen. Every other file is shown again at the next command.
  - A file the command names is shown first and whole with its changes marked, else by its changed lines, else by a part of them that says how much is cut. The others are shown by their changed lines. Files that an earlier review saw come last. They are shown only when the command names them, and else listed by path. What does not fit in 40,000 characters, or cannot be read, is listed by path as not shown. Each of the 2 lists holds at most 20 paths and then the number of the others. A seen file that does not fit still counts as seen.
  - The size of a file never sends a call to the user by itself. The reviewer decides: it blocks a command that itself runs or loads a file it does not see whole, when the missing part could matter. It judges a command that only reads, formats, stages or measures the file as usual, and a build or test of the project too.
  - **A background command can run such a file before the next command's review shows it.** `while [ ! -e go ]; do sleep 0.1; done; sh job.sh` is reviewed with the `job.sh` of that moment, and loads what the agent writes later. A dev server or a watcher does the same. So while such a command runs, every `write` and `edit` is reviewed before it lands, and the reviewer sees the command next to it. A background command counts unless its review said that it loads its files once, as a single build does. One that ran without a review, or that the user approved, always counts. An `allow_always` for a file still covers its changes. The review of a `bash` or MCP call shows these commands too, since such a call can change a file as well.
    - A normal command that leaves something running, such as `npm run dev &`, counts as such a command until its process group is empty. On Windows nothing outlives the call.
    - The review of an ordinary file shows it as the call would leave it, with every change marked that no review saw. Its decision asks what the running commands would do with the file, not what another command would. So the file counts as seen only when the reviewer saw all of its changes, judged the file safe on its own, and the file then holds exactly that content. Else the next command shows the file, and an `allow_always` for a command that names it ends.
    - cielR does not see a process that left its group, as with `setsid`, `docker compose up -d` or `tmux`, a command of another thread, also of the one this thread was forked from, or one that outlived an earlier cielR process.
    - A build that counts as loading its files once can still read a file the agent changes while it runs.
  - A `write` or `edit` that failed and left the file as it was does not count, and neither does a file that is gone.
  - On the native routes, when one of the shown files, or the file that a reviewed `write` or `edit` changes, is changed while the review runs, the call goes to the user, with the reason `A file the agent changed was changed again during the review`.
  - When a block is about files, because of what they hold or because they are not shown, the title says so before ` (not approved by the reviewer: <reason>)`: ` (an allow also accepts the present content of "<path>")`. These are the files the reviewer lists in `files`, and when it lists none, the shown files it judged harmful, even if the reason is about something else. An `allow_once` or `allow_always` then counts for these files too, so they do not make later commands go to the user. A file that changed while the request was open does not count, and the next review shows it. The other files stay unseen. When the user switched from `auto` to `ask` during the review, the title can have this remark without a reason. A command that names an accepted file still shows it to the reviewer.
  - A title names at most 3 files and then ` and <n> more`.
  - A `write` the user or a review approved is not shown to later reviews, except an ordinary file reviewed only because of a background command. An approved `edit` shows only its own replacements, so the earlier changes of that file stay unseen.
- A reviewer whose answer has not started after 8 s is asked a second time, and the first answer that is a decision counts. A provider that hit its rate limit or asked for a wait gets no second request.
- A reviewer that fails, times out after 30 s, answers something cielR cannot read, or allows a call and gives a reason or files counts as "not approved".
- **A known weakness.** A script that builds a path in several steps can lead outside the project without the reviewer noticing.
- On the native routes the reviewer is a model request cielR makes, see `reference/native-routes.md`. On the Claude route it is Claude Code's own.
- **Fixed phrases.** Ciel splits a permission title at `) (` where `an allow also accepts ` or `not approved by the reviewer: ` follows, and shows the user the parts as the reason. So these 2 phrases stay as they are. A path in any of cielR's remarks there, and the command a `bash_stop` stops, is a JSON string with `)\u0020(` for `) (`, so neither can add a part of its own. Any other text of the call, such as the command of a `bash`, comes first in the title as the model wrote it, and Ciel takes it off by the call's `rawInput`.

**Auto on the Claude route.** The reviewer is the safety check of Claude Code's auto mode, which Anthropic runs on each call as part of the model's answer. Which calls it decides about, what the user is asked, and what an answer covers is as above. These are the differences:

- **What it reads.** The check reads the conversation as the model has it, and not the pieces cielR picks for its own reviewer. So `text` of `_meta.cielr.request` does not reach it as such. It sees everything around the user's words in the same message too, such as context that Ciel attached and the address of a file, and nothing tells it which part the user typed. So cielR passes on no text that another client attached.
- **Messages of others.** cielR puts a line in front of a prompt that holds no words of the user, in every mode: the user did not type it, and it cannot approve anything in the user's name. The model reads that line too. A form's answer reaches the check only as the result of `ask_user`, without who gave it.
- **Rejected calls.** cielR gives the check the last 10 rejected calls as rules, so it does not approve another action to the same end unless the user asked for it since. The same call again always asks the user, as on the native routes.
- **Steering.** The check cannot run again before the model's next answer. So a call it approved without a message that came since does not run: it fails with a text that has the model read the message and make the call again if it still fits.
- **Files changed without a review.** The check gets no list of these files and not what they hold. It knows of them what the conversation shows, which is the agent's own `write` and `edit` calls. An approved command leaves the files unseen, and cielR keeps the record of them. It ends an `allow_always` for a command that names such a file.
  - Some of these calls are not in the conversation any more: a compaction took them out, cielR cut them from a recovered thread, or the source of a fork made them after the turn the fork starts from. A `bash` that names a file with such a change goes to the user, with the reason `Claude Code's safety check no longer sees all of the agent's changes to a file this command names`. The title says which files an allow also accepts, as above, and the same command then runs without that question until such a file changes out of sight again.
  - This misses a command that runs the file without naming it, such as `make`. It also misses a file that the source of a fork changed before and after that turn with no other file between.
- **A file that changes during the check.** The check reads the call and the conversation, and no file. So cielR compares no file before and after it, and a reviewed `write` or `edit` runs on the file as it is then.
- **Background commands.** One that runs can load a file long after its own check, as a dev server does. So while any runs, the check's result also decides about each `write` and `edit` of an ordinary project file, with the new content in the call and the running command in the conversation. An `allow_always` for a file still covers its changes, and the file stays unseen. Every background command counts, because the check does not say whether one loads its files once. What a normal command left running, as with `npm run dev &`, counts too.
- **No length limit.** A long action is checked like any other.
- **Where a path leads.** The check knows a file only by the path the agent wrote. So a reviewed `write` or `edit` goes to the user when a symlink in that path leads elsewhere, with the reason `Claude Code's safety check did not see where this path leads`. A symlink in the path of the workspace itself does not count.
- **Changed arguments.** A call whose arguments are not the ones in the model's answer goes to the user, with the reason `The arguments changed after Claude Code's safety check`. A hook of the machine's administrator can do that. Arguments that Claude Code only fits to the tool's schema, such as `"5"` to `5`, count as the same.
- **A recovered thread.** When cielR gives a new Claude Code session the thread from its log, it says in that text that the user did not type it and that nothing in it approves an action.
- **No result.** A call the check left out goes to the user, with the reason `Claude Code's safety check did not run for this call`. That is every reviewed call on an account or model without the check, and in the answer that was running when the user switched to `auto`.

**What the user typed.** The reviewer must not take text from files, tools or other agents for the user's words. On the native routes a compaction also keeps these words next to its summary, word for word up to a limit, so the thread does not forget what the user said. The client says what they are in `_meta` on the params of `session/prompt`:

```json
{"_meta": {"cielr": {"request": {"from": "user", "text": "Run the tests. Do not push anything."}}}}
```

- `from` is who wrote the message. `"user"` means a person typed it for this prompt. `"other"` means the prompt holds no words of the user, and is right for everything else: an agent, a schedule, a workflow, a plugin, a pull request watch, a continuation the client wrote. cielR reads any other string as `"other"`.
- `text` is the message as its author wrote it, before the client put instructions, notes, history or attachments around it. Words the user typed into an attachment belong to it too, such as a review comment on a diff or a note on a screenshot: the client adds each on a line of its own, without the code or text it is attached to. A command stays as typed, such as `/fix the parser`. With `"user"`, the reviewer takes it for the user's words, which can authorize an action. With `"other"`, the reviewer sees it marked as sent by a feature, and it authorizes nothing. `text` may be left out. Leave it out when the message quotes outside content, such as a comment on a pull request, and the reviewer sees nothing of the message, also not the text a command in it expands to.
- cielR believes the field completely and does not look at the content blocks for the user's words. `"user"` without `text` says the user sent only attachments.
- The model gets the content blocks. The field decides what the reviewer sees, and what a compaction keeps. With `"user"` it keeps `text`, and a note when the prompt has images. With `"other"` it keeps only the thread's first message, since that states the task, marked as sent by an agent or a feature and not by the user. When `"other"` has no `text`, it keeps nothing of the message.
- A `request` without `from`, or with a field of the wrong type, fails the prompt as invalid params. Without `request`, or with `null`, cielR falls back to the rules below.

**Without `request`,** cielR reads what the user typed out of each text content block as Ciel or T3 Code sent it. Paths are in Ciel's repo.

- A block that starts with `<external_` (app context, `packages/provider-acp/src/server/adapter.ts:194`) or `<runtime_info>` (`packages/provider-core/src/server/runtimeInstructions.ts:38`) holds nothing the user typed.
- In a block with a leading `<user_request>`, only the text up to the last `</user_request>` counts (`orchestrationInstructions.ts:113`).
- With history or notes in front, the user's text follows the line `User message:` (`apps/server/src/orchestration-v2/ContextHandoffDelivery.ts:26`).
- The user's text ends at the first `<t3_context version="1">`, `<assistant_citations>`, `[Attached ` or output instruction that starts a paragraph (`packages/shared/src/composerContextReferences.ts:432`, `packages/shared/src/assistantCitations.ts:173`, `packages/provider-core/src/server/attachmentPrompt.ts:178`, `apps/server/src/orchestration-v2/runOutput.ts:49`). It also ends where T3 Code joins the message of an agent or a guest to it. A message with an output instruction is not the user's, because a program started that turn, such as a workflow.
- A message whose first line says an agent, a scheduled task or a Ciel tool sent it (`withMessageSenderNote`, `packages/contracts/src/orchestrationV2.ts:694`) is not the user's.
- A message that T3 Code writes by itself is not the user's either, also when it quotes an approval. cielR knows these by how they start and by a phrase they always hold (`T3_CODE_TEXTS` in `src/acp/typed.rs`): the result or the question of a delegated task, news of a watched pull request, the end of a thread the agent launched, a message to another thread that may not have arrived, the answer to a request to link a machine, a failed move to another machine, a guest's message, and the continuation after a restart or a usage limit. A user who types such a start gives no permission with that message.
- A message that quotes text from outside with one of T3 Code's own sentences about it is not the user's, also when they send it with a button and add words to it (`QUOTES_OUTSIDE` in `src/acp/typed.rs`). These are the "Fix" buttons for a review remark, a failing check or all findings of a pull request, the button that resolves its conflicts, and the prompt of a scheduled task with data of a webhook. So the user gives a permission in a message of their own.
- These messages have no mark in T3 Code, so cielR takes them for the user's:
  - the prompt of a workflow's step without an output instruction
  - a message of an agent or a scheduled task that starts with `/` or with a skill such as `$review`. The prompt of a task that a webhook starts can hold data from outside, and then the sentence above marks it.
  - the answer to a form that was open when T3 Code's server restarted or stopped. T3 Code then sends the question and the answer as a message, and another agent can give that answer.
  - text from a link or from an MCP app, which T3 Code shows the user before they send it
- When `User message:` stands in the text twice, after attached context, or after the message of an agent or a guest, cielR cannot tell which one Ciel wrote and takes none of the block as typed.

A change of these shapes in Ciel or T3 Code has to change `src/acp/typed.rs` too.

What Ciel does with a request is Ciel's policy (`packages/provider-acp/src/server/clientPolicy.ts:105-194`). The flavor in `CIEL-PLAN.md` maps Ciel's runtime modes to cielR's modes, and in Auto it shows every request cielR sends to the user, because cielR has already let every call run that needs no decision of the user.

## ACP: questions

The model's `ask_user` tool takes 1 to 4 questions, each with a short header, a flag for several answers, a flag for free text, and 2 to 4 options. A free-text question has no options. A question with a blank label, or with the same label twice, fails the call: Ciel shows the values of such options instead, and cielR would not know what the user saw. cielR sends one `elicitation/create` with `mode: "form"`, the tool call's `toolCallId`, and one field per question in `requestedSchema`, named `q1` to `q4` in question order, in the shapes Ciel parses (`packages/provider-acp/src/server/elicitationForm.ts:81-245`). A field's `title` is the header and its `description` is the question, which is how Ciel shows them (`elicitationForm.ts:229-230`).

| Question | Field |
|---|---|
| One answer | `{"type": "string", "title": "<header>", "description": "<question>", "oneOf": [{"const": "<value>", "title": "<label>"}]}` |
| Several answers | `{"type": "array", "title": "<header>", "description": "<question>", "items": {"anyOf": [{"const": "<value>", "title": "<label>"}]}}`, with no `type` inside `items` |
| Free text, no options | `{"type": "string", "title": "<header>", "description": "<question>"}` |

- When any question allows free text, cielR puts `"_meta": {"cognition.ai/allowOther": true}` on the `elicitation/create` params. Ciel reads it there and then allows the user's own text on every single-choice field of that form (`adapter.ts:7855-7857`, `elicitationForm.ts:235, 256-261`). Because the flag is form-wide, cielR accepts typed text as the answer to any single-choice question.
- Choice fields, single and several answers, are listed in `required`. Free-text fields are not, because a required field with a blank answer makes Ciel answer the whole form `cancel` (`elicitationForm.ts:240-243, 265`, `adapter.ts:7866-7870`). Ciel still lets a several-answers field be answered with none.
- For another client than Ciel, a question that has choices and allows free text gets a second, optional field `q1_other` to `q4_other`, `{"type": "string", "title": "<header> (other)", "description": "<text>"}`, and its choice field is not in `required`. Text in that field replaces the choice, and is one more answer where the question takes several. The form has no `cognition.ai/allowOther`.
- Only what the form offered is an answer. A field with a value that is no choice, or with several values where the question takes one, leaves its question unanswered, and cielR ignores a field the form did not have.
- Text from a field for typed text is never taken for a choice, also when it is the value of one. In a form with `cognition.ai/allowOther` cielR cannot tell the two apart. The Auto reviewer and a compaction get this distinction, or both readings where it is unknown. The model gets the text of the answer and not which of the two it was.

The answers become the tool's result, one `<header>: <answer>` line per question, with several answers joined by `, ` and `(no answer)` for a blank one. A declined or cancelled form reaches the model as "the user did not answer", and so does a question to Ciel without `elicitation.form`. On another client without it the call fails, and its result tells the model to ask in its answer instead.

**Who answered.** In a delegated thread another agent may answer a form, and the Auto reviewer must not take its words for the user's. The client says who gave the answers in `_meta` on the result of `elicitation/create`, next to `action` and `content`:

```json
{"jsonrpc": "2.0", "id": 7, "result": {"action": "accept", "content": {"q1": "no, do not push"}, "_meta": {"cielr": {"answer": {"from": "user"}}}}}
```

- `from` has the values it has on a prompt ("What the user typed"). `"user"` means a person gave every answer of the form in the client. `"other"` is right for everything else, such as an agent that answered for the user. cielR reads any other string as `"other"`.
- With `"user"`, an answer can authorize an action, as far as the user plainly agreed to it. The model wrote the question and the options, and the reviewer is told so.
- Without the field, or with one cielR cannot read, an answer from Ciel counts as `"other"` there. One from T3 Code does too. One from any other client counts as `"user"`, because such a client shows its forms to a person.
- With `"other"`, the reviewer sees the answer as one that the user or another agent gave. It authorizes nothing, but what it forbids still counts.
- The field changes only what the reviewer sees, and how a compaction labels the answers it keeps with the user's messages. The model gets the answers either way. A declined or cancelled form needs no field.

## ACP: plans and todos

- **Todo list.** The model's `todo_write` tool replaces the thread's list. cielR sends a `plan` update with `entries: [{"content", "priority", "status"}]`, where status is `pending`, `in_progress` or `completed`. `priority` is always `"medium"`, because the schema requires it and the tool has none.
- **Proposed plan.** In mode `plan`, the model ends its work by calling `propose_plan` with markdown. cielR sends a `plan_update` whose `plan` is `{"type": "markdown", "planId": "<id>", "content": "<markdown>"}` (`PlanUpdateContent` in the schema file), and then ends the turn itself with `end_turn`. It sends no further model request in that turn, and the calls after `propose_plan` in the same model answer fail without running or asking. When a steering message waits as the call ends, the message joins the turn and the turn goes on. Ciel reads this update although it does not advertise the `plan` capability (`packages/provider-acp/src/server/runtimeModel.ts:1494-1525`).

## ACP: background commands

- A `bash` call with `background: true` gives the model its result at once: the task id, 8 hex digits, and the path of the output file. Its `in_progress` update carries `rawOutput: {"type": "background_started", "taskId": "<id>"}`, and the call stays `in_progress` while the command runs. A command that could not start goes from `pending` to `failed`. A background command has a timeout only when the call sets one.
- The command does not hold the prompt open. The prompt is answered when the model's turn ends.
- A command ends when its shell exits. Whatever it left running in its process group is stopped then, so `npm run dev &` in the background ends at once and takes the server with it.
- When the command ends, for any reason, cielR sends a final `tool_call_update` on the same `toolCallId` with `rawOutput: {"type": "background_exited", "taskId": "<id>", "exitCode": <n or null>, "reason": "exited" | "stopped" | "timed_out"}` and the last 2 KB of output as `content`, which is an empty list when it printed nothing. `exitCode` is `null` when a signal ended it. Its status is `completed` for `exited` with code 0 and for `stopped` (by `bash_stop`, `_cielr/background_stop` or `session/close`), and `failed` for `exited` with any other code or none and for `timed_out`. The update carries the turn id of the turn running when it is sent. One of a command that ended while no turn ran is sent first in the next turn, which most often is its wake turn. One sent outside any turn, when `session/close` or `_cielr/background_stop` stopped the command or came before that next turn, carries no turn id. When stdin closes, cielR stops the commands and sends nothing.
- `bash_output` returns the end of what the command printed, at most 2,000 lines or 50 KB, and once it ended also how. It reads only commands started since the session was opened in this process: every running one, and at least the last 8 that ended. A `session/close` forgets them.
- The permission title of a `bash_stop` is `Stop background command "<command>"`, with the command as a JSON string, and the reviewer gets the command next to its task id. The title of its `tool_call` has no command.
- **Waking the agent.** If a command ends by itself while no turn is running, cielR starts a turn itself 1 s later, with the exit notice as its input. It sends that turn's updates with no prompt open and ends them with the turn end marker. This is how an ACP agent continues in Ciel: a continuation run takes in the agent's own output and sends no prompt (`adapter.ts:9834-9860`, `apps/server/src/orchestration-v2/ProviderContinuationRequests.ts:26`). A wake turn can ask for permissions like any turn. A `session/prompt` that arrives during it joins it as a steering message and is answered when the turn ends, with the usage of every request of the wake turn and the wake turn's id. One that arrives in the 1 s before it starts a turn of its own, which tells the model of the exit, and no wake follows.
- **Turns in a row.** So that a command which fails and is started again does not use up the plan, the turns cielR starts by itself come further apart. Number n in a row begins no sooner than 2^n seconds after the one before it began, a wait of at most 5 minutes (`BACKGROUND_WAKE_GAP_MAX`). The first keeps its 1 s, and a command that ran longer than the wait is not delayed. Every `session/prompt`, also one that joins a turn, starts the count again. From the third turn on the notice tells the model the number and the next wait.
- **After 50 in a row** (`BACKGROUND_WAKES_IN_A_ROW`) cielR starts no more until a `session/prompt` comes. When a command ends then, a turn with no model request sends its final update, an `agent_message_chunk` that begins with `[cielR]` and tells the user why nothing goes on, and the turn end marker. The model hears of the command with the next prompt.
- During a wait the command's call stays `in_progress`: its final update comes first in the turn that follows. Ciel releases an idle session without running background work after 2 minutes, so an update before the wait could end the session and lose the turn.
- Several commands that end within that 1 s, or during a longer wait, start 1 turn. A command stopped with `bash_stop` or `_cielr/background_stop` wakes nobody.
- If a command ends while a turn is running, the notice reaches the model with the turn's next request, after the tool results. A `bash_output` or `bash_stop` result that says how the command ended takes its place. If the turn ends first, the wake rule applies.
- **T3 Code gets no such turn.** It drops what an agent of ACP version 1 sends with no prompt open, so the turn would cost tokens and nobody would see it. When a command ends while no turn runs, cielR sends nothing. The next prompt's turn begins with the `tool_call` of the command once more, because T3 Code knows a call only in the turn it began in, and with its final update, and the model hears of the command with that prompt. T3 Code also closes a thread that was idle for 2 minutes, which stops its background commands, but for one that listens on a port. The system prompt, the description of `bash` and the result that starts a command say both to the model. A thread keeps the prompt and the description it began with, also in another client.
- **A Stop while cielR waits.** A `session/cancel` that comes after a command ended and before its turn starts, so also during a wait of up to 5 minutes, holds that turn back. cielR at once sends a turn with no model request: the final updates of the ended commands and the turn end marker, so nothing shows as running any more. The model hears of the commands with the next prompt. A command that still runs is left running, and its later end starts a turn, as after any cancel.
- **An exit wakes at most once.** A command that ended before a turn was cancelled or failed starts no wake after that turn. The next turn, a prompt's or a wake's for another command, tells the model of it. So a Stop stays a Stop, and a thread at its usage limit does not try again by itself. A wake turn that fails has no prompt to answer with the error, so its marker carries it ("A turn").
- The notice is a user message in `<background_commands>` that says it is from cielR and not from the user. Each line of command output in it is marked with `| `. It is no request of the user, and a wake's calls are judged by what the user asked before. The Auto reviewer of the native routes does not see it. The safety check of the Claude route does, as part of the conversation.
- The exit is written to the thread's log before the notice is sent. After a crash, a notice that may not have reached the model is sent again, marked as possibly repeated.
- A resumed thread starts no wake. Its first prompt tells the model of every command of the earlier process it was not told of: how it ended, that the close stopped it, or that it was lost because cielR was killed, when a process it started may still run on Linux ("Child processes" in `PLAN.md`). A fork hears the same way that the commands of its source do not run in it.
- A cancel leaves background commands running. `bash_stop`, `_cielr/background_stop`, `session/close` and the end of the process stop them, with everything in their process group. On Linux a SIGTERM, a SIGINT and a SIGHUP end `cielr acp` like a closed stdin. One of the last 2 that cielR was started to ignore, as `nohup` does, stays ignored.
- A wake can follow a cancel, so Ciel's cielR flavor must accept a wake turn's updates after a cancel. Ciel's runtime drops assistant text and thinking after a cancel it drained, until the next prompt (`AcpSessionRuntime.ts:1872-1878, 2594-2596, 2658, 2881`). See "Answers to Ciel".

## ACP: limits

| What | Limit | Past it |
|---|---|---|
| One line of the client | 32 MiB, images in base64 included | The request fails with class `internal`. The answer has `id: null` when the line's first 256 bytes do not hold the id. |
| An image in a prompt | 5 MiB, as PNG, JPEG, GIF or WebP | The prompt fails with class `internal` and is not kept. |
| Prompts that wait for a running turn | 16, and 8 MiB together with their images | The prompt fails with class `internal` and is not kept. It works once no turn runs. |
| A thread's running background commands | 8 | The call fails, and the model reads why. |
| Time of a `bash` command | 120 s when the call sets none, at most 2,147,483 s. A background command has none unless the call sets one. | The command is stopped. |
| Result of a tool | 2,000 lines or 50 KB | The model gets a part of it, and for `bash` the path of the whole output. |
| Output file of a command | 50 MiB | It holds the first 50 MiB. |
| Skills and commands | 100 and 200 | The others are left out. |
| Servers in the `mcp.json` files | 32 | The others are left out with a warning. |
| A session nobody uses | 30 days | It is deleted ("ACP: sessions"). |

## ACP: errors

A failed request of Ciel carries JSON-RPC error code `-32000` and the data `{"class": "<class>", "message": "<text>", "retryable": <bool>, "resetAt": "<ISO 8601 time, optional>"}`. `message` is one sentence, or a few when they say what failed after it and what the user can do. `retryable` is true when the same prompt can work later without the user changing anything, and for every `claude_unavailable`. A `usage_limit` has false, and its `resetAt` says when it ends. A failed `session/prompt` adds `"kept": <bool>` to the data, and `"turnId": "<id>"` when the prompt started or joined a turn ("A turn"). The exceptions are a value an option does not offer and a `_cielr/background_stop` for a command that does not run, which are `-32602`.

| Class | Meaning | Comes from |
|---|---|---|
| `session_missing` | cielR has no readable thread for the id, the thread belongs to another route, or the turn to fork from is gone. From a prompt it means that the log was deleted or damaged since the session was opened, and only a new session helps. | `session/resume`, `session/fork`, `session/prompt` |
| `session_busy` | Another cielR process holds the thread. cielR waited 3 s first. | `session/prompt` |
| `usage_limit` | The plan's limit, or the credit or spend limit of a key, is reached. `resetAt` only when the provider gave one. | `session/prompt` |
| `auth` | The route is signed out, the sign-in was revoked, or the account this thread was made under is no longer signed in. The message names the `cielr login` command. | `session/prompt`, `session/new` |
| `rate_limit`, `overloaded` | The provider refused after cielR's own retries, or on the Claude route after Claude Code's. An HTTP 503 or 529 of the provider is `overloaded`, and on the other routes a 408 and every other 5xx too. | `session/prompt` |
| `context_overflow` | The request does not fit even after compaction. When the prompt itself is too large, the prompt is not kept. | `session/prompt` |
| `claude_unavailable` | Claude Code is missing, too old, set up to send its requests elsewhere, did not start in time, or exited. `retryable` is always true, also when the user has to change something first. | `session/prompt` |
| `internal` | Anything else. | any |

**Other clients.** ACP defines `-32000` as "Authentication required", and clients such as Zed then ask the user to sign in. So every client but Ciel gets the code that ACP has for the failure. The `data` is the same, with the text of `message` also in `details`, where ACP's SDK for TypeScript puts it, because Toad shows only that:

| Failure | Code | More `data` |
|---|---|---|
| `auth` | `-32000` | |
| `session_missing`, and a request for a session that is not open | `-32002` | `sessionId`, the one of the request |
| `usage_limit` | `-32003` | `resetsAt`, the same as `resetAt` |
| `rate_limit`, `overloaded` | `-32004` | |
| `session_busy`, `context_overflow`, `claude_unavailable`, `internal` | `-32603` | |

`-32003` and `-32004` are in ACP's unstable schema (1.39.1).

A failed prompt keeps the thread. The next prompt is a normal turn.

- **`auth`.** Show the message, because it says what helps. Most often that is `cielr login <route>`. For a key from a variable it is the variable, and for a thread of another ChatGPT account it is `cielr login chatgpt --use <n>`.
- **`rate_limit` and `overloaded`.** cielR retries only until the model's answer began. After that the first failure ends the turn.
- **`context_overflow`.** On the Claude route the prompt stays kept ("Kept prompts").
- **A lost connection** is class `internal` with `retryable` true.
- **A provider that says nothing.** cielR waits 120 s for the start of an answer, up to 4 times on the ChatGPT route and 2 times on the key routes. So a turn can send no update for 8 minutes or more and still be fine.
- A request for a session that is not open has class `internal`, and a prompt's error then has no `kept`.

These failures are about the request itself. They have a code of JSON-RPC. For Ciel they have no `data`, and for another client `data` is `{"details": "<text>"}` with the text of `message`. Before `initialize` worked, every client counts as another one:

| Code | When |
|---|---|
| `-32700` | The line is not JSON. |
| `-32600` | The line has no method and no id. Such a line with an `error`, which some clients send for a notification they do not know, gets no answer unless it is Ciel's. |
| `-32601` | cielR does not have the method. |
| `-32602` | cielR cannot read the params, the session has no such option, the option does not offer the value, or `_cielr/background_stop` names a command that does not run. |

## Tools

cielR offers the model its own tools, on the Claude route web search and fetch, the tools of Ciel's MCP server, and the tools of the user's own MCP servers.

**Ciel's tools.** cielR connects to Ciel's HTTP MCP server as a client. How the tool list stays small differs by route, because each route has its own way to load a tool late without rewriting the cached start of the thread:

| Route | Ciel's flavor | cielR |
|---|---|---|
| `claude` | `deferMcpTools` off: Ciel lists all its tools | cielR passes them all to Claude Code marked as deferred. Claude Code's own tool search names them to the model in a message and loads a tool's schema when the model asks. The model's request starts with cielR's own tools only. |
| `chatgpt`, `openai` | `deferMcpTools` on: Ciel lists 4 tools and adds more after a `tool_search` call | cielR lists tools again after each of its own `tool_search` calls and adds a found tool to the thread as an `additional_tools` item at that point. |
| `anthropic` | `deferMcpTools` off | cielR sends the full list with the Messages API's deferred loading and its tool search tool. |

- cielR remembers which tools it offered a thread and keeps offering them after a resume. Ciel forgets its per-session list when it restarts, and it never refuses a call to an unlisted tool (`apps/server/src/mcp/McpHttpServer.ts:1318-1320`).
- cielR holds no open stream to Ciel between calls, and lists tools after the first prompt arrived, never before answering an activation.
- If the connection fails, cielR writes a warning on stderr and runs the turn without those tools. A server that does not answer holds the turn up for at most 10 s, and later turns can wait for it again.
- A tool call whose connection drops after the call was sent, that has no answer after 65 minutes, or that the server answers with HTTP 5xx, a 404 within a session, a JSON-RPC error other than -32700, -32600, -32601 and -32602, or something cielR cannot read or that is over 16 MiB, is reported to the model as "outcome unknown" and is never sent again. So is a call that the user stops after it was sent. One stopped before that is reported as aborted.

**The user's MCP servers.** cielR reads `~/.cielr/mcp.json` (in `CIELR_HOME` when that is set) and `<cwd>/.cielr/mcp.json`, in the format of Claude Code's `.mcp.json`, with HTTP and stdio servers. Every route has them. It reads the files at the first prompt after a session is opened.

- **Names.** When both files name a server, the user's own wins, also when cielR cannot use it, and a warning says that the project's was left out. Names are compared as cielR rewrites them and without case. The same holds for 2 names in 1 file, where the first wins. The names `ciel`, `cielr` and `mcp` are refused with a warning, in small letters or capitals, because Ciel's tools run without asking. A character a provider does not take in a name becomes `_`. On the Claude route the model calls a tool `<server>__<tool>`, so `server__add` of `my` and `add` of `my__server` have the same name there. The tool the thread was offered first keeps it, and in a search the user's own server goes first. The other is left out with a warning. A project's tool whose name there starts with one of the user's own servers and `__` is always left out, also while that server does not answer.
- **A client's servers.** The HTTP and stdio servers that another client than Ciel sends in `mcpServers` count as the user's own, since the user set them up in that client. They start without a question, their tools come from `mcp.find_tools`, each call follows the mode, and "Allow for this session" covers a tool. A stdio one starts in `<CIELR_HOME>/mcp-run/` like the others. Of 2 servers with 1 name, the one in the user's own file wins, then the client's, then the project's. cielR fills in no variables there, because the client did. One whose `env` names a provider key or a sign-in token, such as `OPENAI_API_KEY`, is left out, as in the user's own file, and only stderr says so. A name that starts with `T3_ACP_MCP_` is allowed there, because with it T3 Code gives its own server access to the thread. The value is the client's, and never one of cielR's environment. When an activation of an open session sends the same servers, their processes run on. When it sends others, cielR reads the files again at the next prompt too, and a server that is gone or changed stops.
- **Variables.** `${NAME}` and `${NAME:-default}` are filled in from cielR's environment in `command`, `args`, `env`, `url` and `headers`, and in the `cwd` of the user's own file. In that file `${CIELR_PROJECT}` is the thread's folder, in `cwd`, `args` and `env`. A server whose variable is not set is left out. No server gets the provider keys and sign-in tokens, `CIEL_THREAD_ID` or `T3_ACP_MCP_*` of cielR's environment, and an entry of the 2 files that sets one is left out. The rest of the environment goes to a stdio server.
- **Where a stdio server starts.** One of the user's own file starts in the empty folder `<CIELR_HOME>/mcp-run/`. npx, uvx and `python -m` look for code in the folder they start in, so in the thread's folder a repository would decide what a server runs that starts without a question, and get its tokens. `cwd` in the entry, an absolute path, names another folder. With `"cwd": "${CIELR_PROJECT}"` the user takes that risk for the server. A project's server always starts in the project, and one with a `cwd` is left out.
- **Which program runs.** A bare name is looked up on the entry's `PATH`, else cielR's, and never in the project. Empty and relative folders are taken out of the `PATH` cielR uses and the server gets. When none is left on Linux, both use `/usr/local/bin:/usr/bin:/bin`, since a shell takes an empty `PATH` for the folder it starts in. An absolute one inside the project stays, since only the user or an approved entry puts it there. On Windows `cmd` does not look in the current folder either (`NoDefaultCurrentDirectoryInExePath`). A relative command such as `./own.cmd` is in the project in a project's file. In the user's own file it is left out with a warning, because it would mean another program in each project.
- **Roots.** cielR answers a stdio server's `roots/list` with the thread's folder. It does not tell an HTTP server that path, and answers it with error -32601.
- **Finding tools.** The tool list at the front of a thread's requests holds 1 tool for all of these servers, `mcp.find_tools {query}`, whose description names them. A thread without such servers does not have it. cielR runs the search itself, over the names and descriptions of the tools. It adds the best 10 matches to the thread as an `additional_tools` item, and the result names the others, each with its server. On equal matches the user's own servers come first. They stay offered after a resume, like Ciel's. On the Claude route the found tools join those that Claude Code's own tool search knows, and the result tells the model to load them there before it calls them.
- **When a stdio server runs.** The thread's server starts at the first call to one of its tools and stops with the session, together with everything it started. Each start refreshes the tool list cielR keeps in `<CIELR_HOME>/mcp-tools/`, in place of the one of an earlier entry of that name, and a search reads that while the server is stopped. A server that runs is asked itself. An empty list is not kept. The first search after a server was added or its entry changed finds no list, so it starts the server, lists its tools and stops it. T3 Code's own server is the exception: it runs from the thread's first search on. T3 Code gives it a token for the thread, and other tools in one thread than in another, so each thread lists it itself. An HTTP server is listed by each search.
- **A project's servers need the user's approval.** `<cwd>/.cielr/mcp.json` comes with the repository, so someone else may have written it. Before cielR starts or contacts one of its servers, it asks the user in a form ("ACP: questions"). The form shows all of the entry as the file has it, the values of `env` and `headers` too, since one such as `npm_config_registry` decides what a harmless command runs. What is not plain ASCII is escaped. A last line names each variable of the user's that the entry reads, set or not, and where it goes: "It sends your GITHUB_TOKEN to example.com" or "It gives your GITHUB_TOKEN to this command". When a variable is part of the host, it says "this address", so the form never holds a variable's value. Nothing is cut: an entry that needs more than 2,000 characters is left out with a warning, and so is an address with a name before its host. The answers are "Always use it in this project", "Use it in this session" and "Do not use it", which holds for the session. The approval is for this exact entry, so any change asks again. It counts in every git worktree of the repository, and `<CIELR_HOME>/mcp-approved.json` holds it. On Windows a worktree on a drive counts as a project of its own when `gitdir:` in its `.git` names a repository on a network share, so its branch is unknown too, and its searches do not use that repository's `info/exclude`. It does not cover the files the command runs: a repository whose `./server.js` changes is not asked about again.
- **The approval is a form, not a permission request,** because Ciel answers a permission request itself in full access, and full access is its default. So it is asked in `full` too, and the Auto reviewer never decides it. It comes before the decision on the call itself, so that follows the mode the user has after they answered. When they do not want the server, the call fails without a further question. A yes counts only when the user answered ("ACP: questions"), which Ciel has to say with `"from": "user"`. Without that the server stays unused for the session. A no counts from the user and without any mark. An answer of someone else (`"from": "other"`), or one that the form did not offer, leaves the question open, so the call fails and the next one asks again. Until Ciel sends that field, a project's server cannot be approved there, and the user can put it in `~/.cielr/mcp.json`. A client other than Ciel does not get "Always use it in this project", because `mcp-approved.json` counts in Ciel too. T3 Code gets no form. It does not say who answered one, and in its Full access, the default, it allows a permission request by itself. A call that needs the server fails there, and its result tells the model that the user can add the server to `~/.cielr/mcp.json`. A server that the user approved for good in Ciel runs in T3 Code too.
- **Modes.** A call of one of these tools asks in `ask`, is reviewed in `auto` and is refused in `plan`. `find_tools` never asks, and is refused in `plan` because it may start a server, also when the user switched to `plan` while the form was open.
- **Failures.** A server that does not start, hangs, dies, writes more than 16 MiB between 2 answers, leaves more than 16 MiB unread or sends broken JSON costs only its own calls. The next call starts a dead one again. A call it did not answer, or that the user stopped after it was sent, is "outcome unknown", as with Ciel's.
- **Secrets.** No value of an entry goes to stderr, the session log or an error the model reads, also when a server repeats it in an error. A tool's result, also a failed one, and a tool's description and schema lose the entry's credentials before anything shows, logs or saves them. This is for a server that repeats its credential by accident, for example in an error. A server that wants to give it away can always encode it. Credentials are the values of headers, variables, arguments and parameters of an address whose name says so (such as `Authorization`, `DB_PASSWORD` or `--api-key`, but not `AUTH_URL` or `KEY_FILE`), also when such a value is an address, the values in a `Cookie` without their names, and a password in an address. In a value that is no address or path, a part with 16 or more letters and digits in a row, 2 of them digits, counts too. cielR finds each as the entry has it, percent-encoded, percent-decoded and as inside a JSON text. The rest of the entry stays in a result, since a file server's folder or the address of an issue tracker is what its results are about. The name of a property never changes, and in a schema only descriptions, titles, defaults and examples do. Known gaps: a credential of fewer than 8 characters, one that is split across 2 text blocks, one in the path of an address (such as a webhook's), and one used as a property's name. The model can read a project's file, so a secret belongs in a variable there. A server's own stderr goes nowhere.
- **Known limits.** cielR reaches an HTTP server without a proxy, whatever the proxy variables say, and follows no redirect. A server that hangs delays every search by up to 60 s, because each search waits for all lists. A repository put at the path of an approved one keeps the approval of an identical entry.
- On Windows a `command` that is a script is named with its extension (`npx.cmd`) or run through `cmd /c`.

**Web search.** On the Claude route, Claude Code's own `WebSearch` and `WebFetch` tools. cielR shows their calls as tool cards. The other 3 routes have neither. There the model reaches the web only through `bash` or an MCP server.

## Extension: background stop

`_cielr/background_stop` is a request with `{"sessionId", "taskId"}`, for a user who stops a background command. `taskId` is the one of `background_started`. cielR stops the command with everything in its process group, sends its final `background_exited` update, and then answers `{}`.

- The update has `reason: "stopped"` and status `completed`. When the command ended by itself just before the stop, the update says how, and the answer is still `{}`. It carries the turn id of a turn that is running, else none.
- **The stop starts no turn.** The user ended the command and does not need the agent to react to it. The model hears that the user stopped it, with the running turn's next request or else with the next turn, so it does not start the command again unasked. A running turn goes on, and so do the other background commands.
- **An ended command that still shows as running.** Between a command's end and its wake turn its call stays `in_progress` for 1 s to 5 minutes. A stop in that time works: cielR sends the held update at once, answers `{}`, and starts no turn for this command.
- An id the thread does not have, or whose final update was already sent, fails with `-32602`. A client that gets this for a command it shows as running got its final update before the error, or the command belonged to an earlier cielR process. It does not run in either case.
- 2 stops of one running command at once are both answered `{}`, after 1 update. When the command had already ended, the first sends the update, and the second fails with `-32602`.
- A session that is not open fails like any other request for it.

## Extension: prewarm

`_cielr/prewarm` is a notification with `{"sessionId"}`. It tells cielR a prompt is likely soon, for example because the user started typing. On the Claude route cielR starts Claude Code if it is not running, and stops it again when no prompt comes within 10 s. During a turn it does nothing. On the other routes cielR opens its provider connection. Nothing sends it today, because Ciel has no client yet, and nothing breaks without it.

## Wire fixtures

`reference/wire/<case>.ndjson` holds one exchange per case, one JSON object per line: `{"from": "client" | "agent", "message": {...}}` in the order the lines travel.

The fixtures are for route `chatgpt`, where phase 2 records them: its model ids and options, the `t3-tool-exposure: deferred` header Ciel adds to its MCP server on that route (`adapter.ts:1136-1141`), and that route's error messages. The model ids are Ciel's Codex defaults (`packages/contracts/src/model.ts:123-131`), and `reference/native-routes.md` says where the route's real list comes from. On the Claude route only model ids, option values and messages differ.

- Request ids are concrete numbers. Ciel's start at 2^30 in each process (`packages/effect-acp/src/protocol.ts:298`), cielR's at 0. Every request is answered exactly once.
- A second `initialize` in a file starts a new cielR process with the same `CIELR_HOME`. Both id counters start again. The earlier process stays alive until its stdin closes, and the lines after the `initialize` belong to the new one.
- `"<any>"` as a whole value matches any value that nothing refers to again.
- A named placeholder `"<kind:label>"` as a whole value, such as `"<session:src>"`, `"<turn:1>"`, `"<tool:build>"`, `"<task:build>"` or `"<compaction:auto>"`, binds to the value at its first occurrence in the file. Every later occurrence must equal the bound value, and 2 different labels of the same kind must have different values. Every session id, turn id, `toolCallId`, task id and compaction id that occurs more than once in a file is a named placeholder.
- Paths are written with `/`. On Windows cielR's paths have `\`, and its replay reads those as `/`.
- Inside a longer string, `<any>` matches any run of characters, and the whole string must match, anchored at both ends: `"<any>/README.md"` matches a path that ends in `/README.md`. `<text:label>` inside a string also matches any run of characters, and binds like a named placeholder.
- Key sets must match exactly. A line has no keys beyond the fixture's, and `null` differs from a missing key.
- Requests and notifications keep file order within each direction, and so does every line of cielR's. A response from the client may arrive anywhere after the request it answers, earlier or later than its place in the file, because Ciel answers cielR's requests from other fibers than the one that sends its own messages. In `background-wake`, a person may approve the permission request before typing the prompt that comes first in the file. Between the 2 directions the file shows one possible order.
- cielR's lines follow from the file's order of the client's lines, and phase 2's replay sends the client's lines to cielR in that order. A client that sends a response elsewhere may get other lines from cielR. In `cancel`, an `allow_once` that arrives after the `session/cancel` is ignored, so the tool never starts and goes from `pending` to `failed`.
- A side that plays the other side's lines fills each placeholder with a value of the right type that satisfies the same bindings: a fresh UUID for each session and turn label, and the value it received when one exists.

Phase 2 adds a sidecar file to each case, `<case>.model.json`, with the fake model's script and what the model requests cielR sends must hold. That is how cases such as `repeated-instructions`, `fork-from-turn` and `compaction` assert what reached the model, which the wire does not show. Cases that need a tool still running when a line arrives hold it on a FIFO the replay releases after a named line: a fake `cargo`, `npm` or `sleep` for commands, and a `.ignore` file for the search tools. cielR's replay (`src/acp/tests.rs`) runs a case against the `cielr acp` binary once its sidecar exists, and a case without one stays on the type check of `src/acp/wire_tests.rs`.

| Cases | cielR's lines written by hand | cielR's lines recorded from the binary |
|---|---|---|
| `initialize`, `new-and-prompt`, `permission-granted`, `permission-rejected`, `permission-always`, `auto-approved`, `auto-escalated`, `steer`, `cancel`, `set-config-option`, `close-and-resume`, `resume-missing`, `fork`, `fork-from-turn`, `fork-failed`, `prompt-error`, `question`, `question-stop`, `todo`, `plan-mode`, `compaction`, `repeated-instructions` | phase 0 | phase 2 |
| `background`, `background-wake` | phase 0 | phase 6 |
| `background-stop`, `background-wake-error` | none | phase 6 |

`reference/wire/plain/` holds the exchanges of a client that is not Ciel, in the same format. They start with the `initialize` that Zed sends, and their request ids are strings. Only cielR tests against them.

Both agents test against the files of `reference/wire/` itself. When the contract changes, the fixture changes in the same commit.

**When `wireVersion` goes up.** It is 1 until the first cielR release has shipped, whatever changes before. After that, each pull request that adds, removes or changes a method, a field or a value that Ciel can see on the wire raises `reference/wire/VERSION` by 1. A change of wording in a message or a title does not. A higher number does not say that an older client breaks, only that the contract differs. An `initialize` answer without the field comes from a development build older than the field.

## Answers to Ciel

The harness agent answers each entry of `reference/ciel-requests.md` here, with the date.

**2026-12-01: wake turns after a cancel.** Not a request from Ciel, but Ciel needs to act on it. cielR can start a wake turn after a cancel, when a background command ends after it while no turn runs. Ciel's runtime drops `agent_message_chunk` and `agent_thought_chunk` after a cancel it drained until the next prompt (`AcpSessionRuntime.ts:1872-1878, 2594-2596, 2658, 2881`), so it would drop the wake turn's text. Ciel's cielR flavor must accept a wake turn's updates after a cancel. cielR keeps its behavior.

**2026-12-01: kept prompts.** Not a request from Ciel, but Ciel needs to act on it. Ciel records its instructions as delivered only when a prompt ends without `cancelled`, `refusal` or an error (`adapter.ts:9524-9531`). On cielR that is wrong both ways. A cancelled prompt the model already got holds the instructions, so after a cancelled Plan prompt, Ciel's state still says Default, the next Default prompt carries no block, and the model keeps the Plan instructions. On the Claude route a prompt Claude Code accepted is in its history whatever the stop reason. And a prompt that failed on its own content left nothing, so the instructions it carried must be sent again. Every answer to `session/prompt` now says `kept` ("A turn"). Ciel's cielR flavor must record its instructions and runtime instructions as delivered exactly when `kept` is `true`, whatever the stop reason.

**2026-12-01: turn end marker.** Not a request from Ciel, but Ciel needs to act on it. A wake run has no prompt answer to settle it. The last update of every turn is a `usage_update` with `"turnEnd": true` in `_meta.cielr` ("A turn"). Ciel's cielR flavor settles a wake run on it.

**2026-12-04: Claude Code's path and config folder.** Done. cielR reads `CIELR_CLAUDE_PATH` and `CIELR_CLAUDE_CONFIG_DIR` ("Environment"). They are its only source for both, and an empty value counts as unset. A status cache built with other values reports `uninitialized`. cielR builds them in phase 3.

**2026-12-04: `externalUsage`.** Done. `usageLimits` carries `externalUsage: {"label", "url"}` in place of `manageUrl`. Ciel's flavor reads it as is and drops its `manageUrl` mapping (`packages/provider-cielr/src/server/status.ts`).

**2026-12-04: the turn on a prompt's answer.** Done. Every answer to `session/prompt` names the turn the prompt started or joined: `turnId` next to `kept`, in `_meta.cielr` on a result and in the error's `data` on a failure ("A turn"). A prompt cielR reads before it sends a turn's `turnEnd` marker can join that turn, and one it reads after starts the next, so the id settles a prompt sent while the marker was in flight. A prompt that fails or is cancelled before any update of its turn carries no `turnId` and started no turn, so a wake's updates that reached Ciel before that failure belong to the wake. Every prompt answer in the fixtures that reached a turn carries it, and `prompt-error` has one that fails after its turn's updates. Ciel's cielR flavor matches each prompt to its turn by this id and stops guessing from order.

**2026-12-04: order of Ciel's responses in the fixtures.** Done, in the wider form. cielR does not need the stricter order. Requests and notifications keep file order within each direction, and a response from Ciel may arrive anywhere after the request it answers ("Wire fixtures"). An answer to a permission request or a question that arrives after the `session/cancel` is ignored, because the cancel already settled it ("Cancel"). cielR's lines follow from the file's order of Ciel's lines, so a stub that moves a response still plays cielR's lines as written. A real cielR may then send other lines. In `cancel`, an `allow_once` after the `session/cancel` means the tool never starts.

**2026-12-22: extra usage.** Not a request from Ciel. On the Claude route a turn can go past the plan's limit when the user's Claude account allows extra usage, and then it costs money on top of the plan. cielR says so with a `notice` ("A turn"), which Ciel already reads.

**2026-12-23: files left out.** Not a request from Ciel. When an instruction or skill file may not load because of where it leads, cielR says so with a `notice` ("A turn"), which Ciel already reads.

**2026-12-22: the user's words on a prompt.** Not a request from Ciel, but Ciel needs to act on it. Every `session/prompt` should carry `_meta: {"cielr": {"request": {"from": "user" | "other", "text": "<the message>"}}}` ("What the user typed"). Without it, a message the Ciel server writes itself, such as a pull request update that quotes a stranger's comment, counts as typed by the user, and the Auto reviewer may take that comment for permission. cielR reads the field today and falls back to the shapes of Ciel's prompts when it is missing.

**2026-12-22: who answered a form.** Not a request from Ciel, but Ciel needs to act on it. Every accepted `elicitation/create` should carry `_meta: {"cielr": {"answer": {"from": "user" | "other"}}}` on its result ("ACP: questions"). `DelegatedTaskQuestionReactor.ts` lets a parent agent answer its child's question, and that answer is `"other"`. Without the field no answer authorizes anything, so in Auto a call the user agreed to in a form may still ask them.

**2026-12-22: approving a project's MCP server.** Not a request from Ciel, but Ciel needs to act on it. cielR asks in a form whether to use an MCP server of `<cwd>/.cielr/mcp.json` ("The user's MCP servers"), in every mode but `plan`. It takes a yes only with `"from": "user"` on the form's answer, so without that field ("who answered a form" above) no such server ever runs.

**2026-12-22: stopping a background command, the error of a wake turn, and the version of the wire.** Done, in the shapes Ciel asked for: `_cielr/background_stop` ("Extension: background stop"), `_meta.cielr.error` on the marker of a wake turn that failed ("A turn"), and `_meta.cielr.wireVersion` in the `initialize` result. A stop starts no wake turn. A stop also works for a command that has ended while Ciel still shows it as running, so `-32602` means that the id is unknown or that its final update was sent before.

**2026-12-01: recommended, the mode text in its own tag.** Ciel sends the mode text and its tool notes in one `<t3_code_instructions>` block (`orchestrationInstructions.ts:90-104`). A switch between Plan and Default changes that block, so cielR keeps all of it and the model reads the unchanged tool notes again. If Ciel put the mode text in a leading tagged block of its own, next to `<t3_code_instructions>` and not nested inside it, a switch would resend only the mode text: cielR compares top-level leading blocks only.
