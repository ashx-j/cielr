# Ciel's ACP adapter, as cielR's package uses it

Facts about Ciel's code for the agent working from `CIEL-PLAN.md`. Ciel's repo is `/home/server/.t3/projects/project-2`. Line numbers were read on 2026-12-01 at commit `9553d19`. Check each one before relying on it.

What cielR does on its side of each item is in `reference/contract.md`.

## How a provider plugs in

`packages/provider-cielr/` supplies a flavor to the shared ACP adapter in `packages/provider-acp/`. `packages/provider-grok/` shows the package layout. For behavior, cielR is closer to Antigravity (`apps/server/src/orchestration-v2/Adapters/AntigravityAdapterV2.ts`), the one existing flavor that steers with a second prompt.

- The flavor type is `AcpAdapterV2Flavor` at `packages/provider-acp/src/server/adapter.ts:429`. Required fields: `driver`, `capabilities`, `makeRuntime` (line 506).
- Ciel starts one agent process per provider session (`packages/provider-acp/src/server/AcpSessionRuntime.ts:1544-1557`) and kills it when the session is released. Before the kill it sends `session/close` when the agent advertises it (`adapter.ts:10347-10364`).
- ACP threads never share a provider session (`adapter.ts:879`). A fork gets its own session and process: Ciel opens it with `session/new`, configures it, then sends `session/fork` with the source's id (`apps/server/src/orchestration-v2/ProviderTurnStartService.ts:1029-1046, 1484`, `adapter.ts:8655, 11238`, `AcpSessionRuntime.ts:2743-2760`). The fork request carries the new session's cwd.
- An idle session is released after 2 minutes when `capabilities.turns.supportsNativeResume` is true and after 30 minutes otherwise (`apps/server/src/orchestration-v2/ProviderSessionManager.ts:81-84, 574-581`). A session with pending background work is kept for up to 4 hours (lines 84, 1653-1670).
- The status probe runs every 5 minutes (`packages/contracts/src/settings.ts:1111`). It gets no signal that the user asked (`packages/provider-core/src/server/managedProvider.ts:64`). The explicit refresh is the `refreshModels` hook (`apps/server/src/ws.ts:2130-2160`), which runs a normal probe before and after it.
- Each driver gets one default provider instance (`apps/server/src/provider/ProviderInstanceRegistryHydration.ts:52-63`). A thread's continuity is keyed by driver kind and instance (`packages/provider-core/src/server/driver.ts:94-106`). A change of driver is a handoff to a new session (`apps/server/src/orchestration-v2/ProviderSessionTransitionPolicy.ts:40-50`, `ProviderSwitchService.ts:166-170`), and the history arrives as text in the first prompt (`ProviderTurnStartService.ts:2171-2225`).
- Ciel sends an `initialize` that carries protocol version 2 with the version 1 fields (`packages/effect-acp/src/client.ts:693, 1101`). The runtime always advertises `session.compaction` and `session.notices` to the agent (`AcpSessionRuntime.ts:1887-1900`), and the adapter adds `elicitation.form` (`adapter.ts:3059`).
- Ciel puts its own instructions at the front of a thread's first prompt and again after a compaction (`packages/provider-core/src/server/orchestrationInstructions.ts:76-106`, `adapter.ts:9372-9416`). It skips them for a prompt that starts with `/`. The record of what was delivered lives in memory per adapter session (`adapter.ts:2443-2445`), so a released thread gets them again. Keep resending them. cielR drops repeats.
- For each `session/prompt`, record its instructions and runtime instructions as delivered exactly when `result._meta.cielr.kept` or `error.data.kept` is `true`, even after Stop or a refusal. Otherwise leave both records unchanged. If a Plan prompt was kept after Stop, switching back to Default must send the Default instructions again. See “Kept prompts” in `reference/contract.md`.
- A failed `session/resume` is wrapped as a resume error (`adapter.ts:10569-10575`). Ciel then starts a fresh session and hands the history over as text, unless the error is a thread-in-use or unknown-outcome error (`apps/server/src/orchestration-v2/ProviderTurnStartService.ts:1794-1830`). A failed native fork falls back to a fresh session with Ciel's own history the same way (lines 1498-1512). A failed prompt keeps the session (`adapter.ts:8889`). That is why cielR fails an activation only when the thread is gone, and reports everything else at the prompt.
- A continuation run sends no prompt to an ACP agent. It takes in output the agent already produced (`adapter.ts:9834-9860, 10024-10096`, `apps/server/src/orchestration-v2/ProviderContinuationRequests.ts:26`). That is why cielR starts the turn itself when a background command ends.
- The `ciel thread` command line has `list`, `start`, `send` and `show` only (`apps/server/src/cli/thread.ts:880-1111`). Approvals, questions, Stop, fork, rollback, compaction and mode changes go over the websocket API. `auth session issue` prints a token, and `scripts/server-metrics.ts` shows how to connect (`docs/building.md`, "Testing a feature live").
- A leading `/` makes Ciel treat a prompt as a native command (`apps/server/src/orchestration-v2/ContextHandoffDelivery.ts:15-22`).

## One driver per route

cielR serves one route per process, and each route is its own provider in Ciel. Build one driver factory in the package and register a driver per route: `cielrClaude`, `cielrChatgpt`, and later `cielrAnthropic` and `cielrOpenai`. Each passes its route to every cielR command.

A switch between routes is then a change of driver, which Ciel already handles as a handoff. The native Claude and Codex providers stay. The user picks, per thread, between an agent's native harness and cielR.

On the command line a provider is named by its instance id, and `--provider` needs `--model` (`apps/server/src/cli/thread.ts:803`).

## The flavor for cielR

`capabilities` is the flavor's own object, so every static flag can be set there. The adapter overwrites only the flags it derives from what the agent advertises (`negotiatedCapabilities`, `adapter.ts:1023-1052`): model switching, snapshots, fork, fork from a turn, active steering and MCP tools.

Capability flags to set, each with the cielR behavior that backs it:

| Flag | Value | Backed by |
|---|---|---|
| `turns.supportsNativeResume` | true | `session/resume` without replay |
| `sessions.supportsRuntimeModeSwitchInSession` | true | The `mode` option changes at the next tool call |
| `threads.canForkWhileSourceRunning` | true | A fork reads the source's last finished turn |
| `turns.activeSteeringAcceptsAttachments` | true | A steering prompt may hold images |
| `planning.emitsProposedPlan` | true | `propose_plan` sends a `plan_update` |
| `tools.supportsBackgroundWait` | false | With it Ciel offers a wait tool that the ACP path can only answer while a turn is held open (`ProviderSessionManager.ts:627-633`, `adapter.ts:10717-10740`). |
| `subagents.*` | as the ACP base | cielR delegates through Ciel's MCP tools |

The provider status reports all 4 runtime modes in `supportedRuntimeModes` (`packages/contracts/src/server.ts:240`, Grok's list at `packages/provider-grok/src/server/acpSupport.ts:40-44`). A mode missing from that list would run as `approval-required` (`apps/server/src/orchestration-v2/RuntimePolicy.ts:82-91`).

**Auto needs one rule in the flavor.** cielR reviews actions itself in Auto and sends a permission request only for one its reviewer refused. The shared policy would answer every such request with "allow" when no approval or sandbox policy is set (`packages/provider-acp/src/server/clientPolicy.ts:77-81, 175-182`), and production Ciel sets neither (`RuntimePolicy.ts:193-199`). So `permissionDisposition` returns "ask" for every request while the runtime mode is `auto`, as Grok's flavor does: "Auto prompts represent classifier refusals and must reach the user" (`packages/provider-grok/src/server/adapter.ts:428-431`). The replay harness sets policies production does not, so test this against a scratch server.

Flavor fields:

| Need | Flavor field | Notes |
|---|---|---|
| Spawn | `makeRuntime` | Command from the binary resolver in "Bundling" below, args `["acp", "--route", "<id>"]`, plus the provider instance's `launchArgs`. Refuse `launchArgs` that contain `--route`. Keep Grok's containment options `ownDescendantProcessGroups` (Linux) and `ownDetachedProcessGroup` (`packages/provider-grok/src/server/acpSupport.ts:84-94`). |
| Stop | leave unset: `interruptPromptOnCancel`, `restartRuntimeAfterInterrupt`, `terminateRuntimeProcessGroupOnInterrupt`, `preserveRuntimeOnSettledInterrupt` | Grok sets the last 3 (`packages/provider-grok/src/server/adapter.ts:372-381`). With them, every Stop kills and restarts the agent (`adapter.ts:10819-10834`). `interruptPromptOnCancel` makes Ciel stop waiting for the prompt before it cancels (`adapter.ts:721`, default false at 3052). cielR answers `cancelled` itself, so Ciel should wait. |
| Ciel's MCP tools | `mcpOverHttp: true` (line 467) | Ciel sends exactly 1 server list, chosen from what the agent advertises (`AcpSessionRuntime.ts:2374-2388`). |
| Tool list | `deferMcpTools` (lines 468-469): **false for `cielrClaude` and `cielrAnthropic`, true for `cielrChatgpt` and `cielrOpenai`** | See "Tools" in the contract. With it on, Ciel adds a header to the MCP server it hands the agent (`adapter.ts:1140-1141`), and cielR forwards it. With it on, Ciel lists 4 tools and adds more after a `tool_search` call (`apps/server/src/mcp/McpToolExposure.ts:7-12`). The full list is 60,868 bytes (`apps/server/src/provider/agentContextBudget.json`). |
| Reactivation | none | With `loadSession` advertised the adapter always calls `session/load` (`adapter.ts:8343-8345`). cielR does not advertise it, so the adapter calls `session/resume`. Ciel's Claude adapter also works without snapshots (`ClaudeAdapterV2.ts:636`). |
| Fork from a turn | `forkFromTurn` (lines 627-642) | `supported` returns true. `nativeTurnId` reads `_meta.cielr.turnId` from a session update. `forkMeta(id)` returns `{cielr: {turnId: id}}`. Without the field a fork from an earlier message becomes a summary handoff (`apps/server/src/orchestration-v2/CommandPolicy.ts:440-458`). |
| Steering | `steersWithPrompt: () => true` (lines 620-626) | Antigravity sets it (`AntigravityAdapterV2.ts:263`), and its `message_steering` fixture is the template. |
| Compaction | `supportsCompaction` | Ciel sends `/compact`, optionally with instructions (lines 1014-1021, 10586), and reads `compaction_update` (lines 246, 1847, 7386-7391). Ciel can also draw a compaction card from a successful `/compact` alone (`adapter.ts:8930`), so a test must check the update itself. |
| Model | `applyModelSelection`, `ownedModelOptionIds: ["reasoningEffort"]` | Set the model through the option with category `model`, read the efforts it then offers, and set an offered effort. Use the config option path (`adapter.ts:8405-8426`). Grok's version 1 branch (`packages/provider-grok/src/server/adapter.ts:288-363`) calls a legacy model method and is the wrong one to copy. cielR answers a value it does not offer with `-32602`, which Ciel reads as a clean refusal (`adapter.ts:355-356, 8396-8398`). |
| Mode | `sessionModeForPolicy` (line 541, used at 8551-8575), `lockSessionModeToPolicy` (line 540) | `full-access` maps to cielR's `full`, `auto` to `auto`, and the other 2 runtime modes to `ask`. Ciel selects plan mode through the option with category `mode` whose value ends in `plan` (`adapter.ts:1663-1666, 8598-8613`). |
| Approvals | `permissionDisposition`, `approvalOptions` | Start from the shared policy `acpPermissionDisposition` (`packages/provider-acp/src/server/clientPolicy.ts:105-194`). Add the Auto rule above and 1 more: while the interaction mode is plan, a request of kind `execute` is always shown to the user, also in `full-access`. Without it, a shell command could write files in plan mode. cielR offers `allow_once`, `allow_always` and `reject_once`, and Ciel sends `allow_always` for "accept for this session" (`adapter.ts:1672-1688`). |
| Questions | none | Standard `elicitation/create` with a form of up to 4 fields (`elicitationForm.ts:81-218`, `adapter.ts:7848-7885`). |
| Proposed plan | none | cielR sends a `plan_update` with markdown, which the adapter reads on the normal path (`packages/provider-acp/src/server/runtimeModel.ts:1484-1540`). `extractProposedPlanMarkdown` is called only for output that arrives after a turn settled (`adapter.ts:5725-5731`), so it is the wrong hook. |
| Todo list | none | The `plan` update, same file. |
| Commands and skills | `onAvailableCommandsUpdate` (line 483), the workspace snapshot | The composer reads `slashCommands` and `skills` from the provider's workspace snapshot. Grok fills skills from a probe (`packages/provider-grok/src/server/skills.ts:88-142`). cielR's probe is `cielr skills --json --route <id> --cwd <dir>`. |
| Failures | `promptFailure`, `requiresSignIn` (line 452) | See the mapping below. |
| Usage | `replyEndsWithUsageUpdate: true`, `reportsPerTurnPromptUsage: true` (line 736) | The adapter reads `used`, `size` and `cost` from `usage_update` (`runtimeModel.ts:1651-1668`), and treats size 0 as unknown. The per-turn counts come from the prompt's answer. |
| Plan usage | the driver's status | `usageLimits` on the provider status (`packages/contracts/src/server.ts:285`, `providerUsageLimits.ts:47-66`), copied from the status document. Grok's driver shows where it goes (`packages/provider-grok/src/server/driver.ts:211-226`). |
| Images | `supportsImagePrompts` | Ciel sends `{type: "image", data, mimeType}` blocks (`adapter.ts:9283-9288`). |
| Background commands | Grok's set, see "Background commands" below | |

Failure mapping, keeping cielR's class as the stable code:

| cielR class | Where it arrives | In Ciel |
|---|---|---|
| `session_missing` | `session/resume`, `session/fork` | Nothing to map. Ciel's own recovery starts a fresh session with its handoff. |
| `usage_limit` | prompt | class `usage_limit`, with `resetAt` when given |
| `auth` | prompt | class `permission_error`, and `requiresSignIn` true |
| `rate_limit`, `overloaded` | prompt | class `provider_error` |
| `context_overflow` | prompt | class `validation_error` |
| `session_busy`, `claude_unavailable` | prompt | class `transport_error` |
| `internal` | any | class `unknown` |

Ciel has 6 failure classes (`packages/contracts/src/orchestrationV2.ts:1719-1726`). The contract's error data reaches the flavor (`packages/effect-acp/src/errors.ts:264-267`). cielR sends Ciel code `-32000` for all of these. ACP uses that code for "authentication required", so sign-in state comes from the class alone.

## Background commands

cielR keeps a background command's tool call `in_progress` while it runs, answers the prompt when the model's turn ends, and starts a turn of its own when a command ends by itself. Grok works the same way in Ciel, so use Grok's flag set (`packages/provider-grok/src/server/adapter.ts:454-468`):

| Field | Value for cielR |
|---|---|
| `isBackgroundCommandTool` | true for a tool call whose `rawOutput.type` is `background_started` |
| `extractBackgroundTaskId` | `rawOutput.taskId` |
| `extractBackgroundTaskCompletion` | the task id of an update whose `rawOutput.type` is `background_exited` |
| `isProviderWakeNotification` | true for an update that arrives with no prompt open and belongs to a turn cielR started |
| `deferFinalizeForBackgroundWork` | true |
| `enablePostSettleContinuation` | true |
| `wakeOnDetachedRequest` | true. A turn cielR started can ask for a permission before Ciel's run exists (`adapter.ts:5922-5944`). |
| `replyEndsWithUsageUpdate` | true |
| `toolOutlivesPrompt` | unset |

- The driver must pass `continuationRequests` to the adapter, as Grok's does (`packages/provider-grok/src/server/adapter.ts:476-482`). Without it the continuation flag does nothing and wake requests are dropped without an error (`adapter.ts:2404-2408`, `ProviderContinuationRequests.ts:37-43`).
- A command registered through `isBackgroundCommandTool` does not hold its turn open, also with the defer flag on (`adapter.ts:4494`). Grok's `grok_background_bash` fixture shows the turn finishing while the command still runs, which is what cielR wants.
- A late update reaches the finished turn's row (`adapter.ts:5667-5745`).
- Ciel keeps a session with a running command open for up to 4 hours. cielR stops Claude Code within 2 minutes of the turn anyway, so only the small cielR process and the command stay.

Ciel's notes record a stranded background task on Grok (`docs/harnesses.md`, "Unverified"), so prove each point above with a replay fixture before relying on it.

A thread Stop with no running turn answers `no_active_run` (`apps/server/src/orchestration-v2/ThreadManagementService.ts:1474`) and nothing reaches the agent. Ciel's "stop task" is for Claude's own workflows only (lines 1706-1716). On cielR the model stops a command with `bash_stop`, and releasing the session stops them all.

## One hook in the shared adapter

Ash left the choice to the planning agent, which allowed 1 edit to a copied file. It is a new optional flavor field, so the other flavors behave exactly as before. Record it in Ciel's `docs/orchestrator.md` as an intended difference from T3 Code.

**Roll back through a fork.** Today `rollbackThread` always starts a new session and hands the kept history over as text (`adapter.ts:11184-11235`). With the hook, when the flavor has `forkFromTurn` and the target turn has a native turn id:

1. Start the replacement runtime as today, then send `session/fork` there with the source's id and that turn's meta.
2. Only if the fork succeeds, adopt it as the thread's session and store its id. The old session stays usable until then.
3. If the fork fails, or the target is the thread's start or has no native id, fall back to today's path.

Ciel's rollback also restores files (`apps/server/src/orchestration-v2/CheckpointRollbackService.ts:202, 424`). Keep its order and make the conversation step the one that can fall back. Report the outcome per rollback, and leave `checkpointing.providerCanRollbackConversation` false, because that flag changes Ciel's decisions for every rollback and cielR's native path is not always available.

## Bundling

cielR ships inside Ciel, the way T3 Code ships its native resource monitor. Use that as the pattern:

- `apps/server/src/resourceTelemetry/ResourceMonitorBinary.ts` resolves a native binary: an override from the environment first, then candidates beside the server by platform and architecture, with a clear error when none exists.
- The packaged server expects native helpers in folders beside the executable: "Built dist-exe/ciel (expects client/, resource-monitor/, and the runtime-external node_modules beside it)" (`apps/server/scripts/cli.ts:139`).

For cielR:

- **A lock file in Ciel's repo**, `apps/server/cielr.lock.json`: the cielR version, the wire version, and for each platform (`linux-x64`, `win32-x64`) the SHA-256 of its binary.
- **A sync script**, `apps/server/scripts/sync-cielr.ts`: reads cielR's `dist/release/manifest.json` from the folder named by `CIELR_RELEASE_DIR`, checks every hash against the lock, and copies the binaries to `apps/server/cielr/<platform>-<arch>/`. With `--update` it rewrites the lock from the manifest, which is how a new cielR version is taken. The copied binaries are not committed.
- **The build** runs the sync script and fails when a locked binary is missing or its hash differs. `build-exe` places `cielr/` beside `dist-exe/ciel`, next to `resource-monitor/`.
- **A resolver** in `packages/provider-cielr`, `CielrBinary`: the `binaryPath` setting, then `CIEL_CIELR_PATH`, then the bundled binary for this platform beside the server (also when the server runs from source, from `apps/server/cielr/`), then `cielr` on `PATH`. It reports which one it used in the provider's status.
- Until cielR has a place to publish releases, `CIELR_RELEASE_DIR` points at `/home/server/projects/cielR/dist/release` on Ash's server. When it has one, the sync script downloads from there by version, and the hashes in the lock still decide.
- Ciel pins the wire version it was built against and compares it with `wireVersion` in cielR's status document.

## Containment cost

With `ownDescendantProcessGroups`, the runtime tries to own the agent's process tree through a cgroup, and falls back to polling the tree when it cannot (`AcpSessionRuntime.ts:745, 1475, 1614`). The fallback scans every 25 ms for a small tree, up to 40 scans a second for each live session, in Ciel's own process. Find out in phase A which path Ash's server takes. If it polls, find out why the cgroup path is refused and report it to Ash before measuring anything.

## Files of a new driver

New, in `packages/provider-cielr/`:

- `src/server/adapter.ts`: the flavor factory, taking a route.
- `src/server/driver.ts`: the driver factory (`packages/provider-core/src/server/driver.ts:118-133`) and the per-route drivers.
- `src/server/binary.ts`: the resolver from "Bundling".
- `src/server/status.ts`: runs `cielr status --json --route <id>` and nothing else on the timer. It checks that `name` is `cielr` and that `wireVersion` matches, with a 5 s limit.
- `src/server/skills.ts`: runs `cielr skills --json --route <id> --cwd <dir>`.
- `src/server/textGeneration.ts`: `ProviderTextGeneration` is required (`packages/provider-core/src/server/textGeneration.ts:121`). Build it with `fromRunner` over `cielr run --print`, with the prompt on stdin and the selected effort as `--effort`. A request that needs to look at a checkout adds `--read-only --cwd <dir>` (`packages/provider-core/src/server/textGenerationOperations.ts:24-49`). `fromRunner` decodes structured output from the text, so test a commit message, a PR description, a branch name and a review guide, not only a title. Pi's is `packages/provider-pi/src/server/textGeneration.ts`.
- `src/settings.ts`: `makeProviderSettingsSchema` with `enabled` defaulting to true, `binaryPath`, `launchArgs`, `customModels`, and for the Claude route `claudePath` and `claudeConfigDir`, passed to every cielR command as `CIELR_CLAUDE_PATH` and `CIELR_CLAUDE_CONFIG_DIR` (`reference/contract.md`, "Environment"). Pi's schema defaults `enabled` to false.
- `src/client.ts`: `defineProviderClient` with kind, label and icon.

Existing files that name each driver. This list came from 3 reads. Search the repo for how `codex`, `claudeAgent` and Grok's driver kind are registered to find any it missed.

- `apps/server/src/provider/builtInDrivers.ts`: imports, the env union, `BUILT_IN_DRIVERS`.
- `packages/client-runtime/src/providerClients.ts` and `apps/server/src/policy/managedProviders.ts`.
- `packages/contracts/src/model.ts:119-175`: default model, text-generation model, display name. The defaults must be ids cielR offers.
- `packages/contracts/src/settings.ts:1655-1660`: `DEFAULT_ENABLED_DEFAULT_INSTANCES`. Without cielR in it, a provider with no saved settings counts as disabled: Ciel refuses to start its threads (`ThreadLaunchService.ts:1433`) and shows it as disabled to `delegate_task` (`OrchestratorMcpService.ts:2871`). Only `codex` and `claudeAgent` are in it today, so a search for Grok does not find it.
- `packages/contracts/src/settings.ts:1650-1653`: drivers that start disabled. cielR is not one of them.
- `apps/server/src/provider/providerStatusCache.ts:30-36`: driver order.
- `apps/server/src/mcp/OrchestratorMcpService.ts:322`: `FULL_CATALOG_DRIVERS`. A driver outside it shows agents only 8 of its models.
- `apps/server/src/resourceTelemetry/ProcessGroupMetrics.ts:29-34`: `PROVIDER_GROUPS`. Use a pattern anchored to the binary's name, also for `cielr.exe` and a custom path, because `cielr` is a substring of other process names.
- `packages/shared/src/serverSettings.ts:65-72`: `TEXT_GENERATION_FALLBACK_DRIVERS`. Leave cielR out. Adding it would let a failed title on another provider bill the user's cielR route without their choice.
- `apps/server/src/provider/Drivers/ClaudeHome.ts:67` and `apps/server/src/project/AgentSessionScanner.ts:902-908`: Ciel's importer skips Claude threads labelled with its own entrypoint, `t3-code`. cielR labels its Claude threads `cielr`. Skip those too, and check it against a real cielR thread's transcript, also a forked one.
- `apps/server/src/settingsSecrets.ts:26-34` and `apps/server/src/serverSettings.ts:486-488`: for the key-route drivers.
- `apps/server/package.json` and `packages/client-runtime/package.json`: the workspace dependency.

The driver kind is a free-form slug (`packages/contracts/src/providerInstance.ts:12-17`).

## Replay fixtures

- Transcripts are NDJSON at `apps/server/src/orchestration-v2/testkit/fixtures/<scenario>/<driver>_transcript.ndjson`, protocol `acp.ndjson-jsonrpc`, with entries `expect_outbound`, `emit_inbound` and `runtime_exit` (`packages/contracts/src/orchestrationV2.ts:4858-4893`).
- Matching is strict: an outbound line must have the same keys and values, with `<any>` as the only wildcard (`apps/server/scripts/acp-replay-agent.ts:114-145`).
- So every fixture's outbound lines come from Ciel itself. Ciel has a recorder that runs a scenario against a live agent and writes its format: `apps/server/scripts/record-grok-acp-replay-fixture.ts`. Copy it for cielR.
- Before a live cielR exists, record against a stub agent: a small script that answers Ciel with cielR's lines from `reference/wire/<case>.ndjson`. The recorder then captures Ciel's real outbound lines, and the fixture needs no cielR binary.
- A fixture's driver must be in the set at `apps/server/src/orchestration-v2/testkit/ProviderReplayFixtures.ts:30-43`.
- Fixtures are registered in `testkit/fixtures/index.ts`. A fixture variant needs `driver`, `transcriptFile`, `modelSelection` and `assertOutput` (`testkit/fixtures/shared.ts:251-263`).
- The per-driver test is like `testkit/GrokReplayFixtures.integration.test.ts`, with a harness like `Adapters/GrokAdapterV2.testkit.ts:104`. Check `testkit/ReplayRuntimeInstructions.ts:9` for per-driver instruction defaults.
