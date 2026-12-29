# cielR in Ciel: build plan

This plan adds cielR to Ciel. cielR is a small Rust coding-agent harness that runs threads on a Claude subscription and a ChatGPT subscription and speaks ACP on stdio. Another agent builds the cielR binary from `PLAN.md` in this folder. You build Ciel's side: one new package, `packages/provider-cielr/`, on top of Ciel's shared ACP adapter, plus 1 small hook in that adapter.

The goal is that a Ciel user who picks cielR for a thread has the features they have on the native Claude and Codex harnesses, with less memory and CPU. `reference/contract.md` lists the features, and what is left out, under "Features".

The two sides meet at `reference/contract.md` and the exchanges in `reference/wire/`. The harness agent owns both and you never edit them. When Ciel needs something different, write it in `reference/ciel-requests.md`, which only you edit, and carry on with the parts that do not depend on it.

**Where everything is.** This plan and the files it names live in `/home/server/projects/cielR/` on Ash's server. Every path that starts with `reference/` or `dist/` is relative to that folder. Your code goes in Ciel's repo, `/home/server/.t3/projects/project-2`, where every other relative path points.

Work through the phases in order. A phase is done when every check passes, or when you have reported to Ash why one cannot.

## Before you start

- Ciel's repo is `/home/server/.t3/projects/project-2`. Read its `AGENTS.md`, `docs/building.md`, `docs/harnesses.md`, `docs/orchestrator.md` and `docs/upstream-agents.md`. `docs/building.md` decides how work lands, who reviews it and how a test server runs. Where it and this plan differ, it wins.
- Read `reference/contract.md` and `reference/ciel-adapter.md` in this folder.
- cielR's builds are in `/home/server/projects/cielR/dist/`: `dist/cielr` to run on this server, and `dist/release/` with one binary per platform and a `manifest.json`. The harness agent replaces them only at the end of a phase, and the manifest names the phase and the wire version.

| Your phase | Needs from `PLAN.md` |
|---|---|
| A, C, F | Phase 0: the files in `reference/wire/`. No binary. |
| B | Phase 2: `cielr acp`, `cielr status`, `cielr skills`, `cielr run --print` on the ChatGPT route |
| D | Phase 3: the Claude route |
| The 2 key-route drivers | Phase 5 |
| E | Phase 6: background commands |
| G | Everything above. Its Windows checks need phase 7's `dist/cielr.exe`. |

## Decisions

Ash decided:

| Decision | Reason |
|---|---|
| The user chooses per thread between an agent's native harness and cielR | Ciel's Claude and Codex providers stay as they are. cielR's providers sit next to them. Nothing is replaced and no default changes. |
| Each cielR route is its own provider in Ciel | A switch between subscriptions is then Ciel's existing handoff. Neither side needs route logic. |
| cielR comes bundled with Ciel. Its source stays in its own repo. | The user installs Ciel and gets cielR with it, with no separate download. Ciel's repo stays TypeScript only: its build takes cielR's finished binaries, pinned by hash. |
| Every feature a T3 Code thread has should work on an cielR thread | Scope may grow for that, as long as cielR stays light. |

Ash left the remaining choices to the planning agent, which decided on 2026-12-01:

| Decision | Reason |
|---|---|
| The package sits on the shared ACP adapter | One small package, not a new adapter. |
| 1 optional hook is added to the shared adapter, a copied file | It gives a rollback its full history in place of a text summary. No other flavor changes behavior. `reference/ciel-adapter.md` describes it. |
| A background command does not hold its turn open, and the agent continues by itself when the command ends | A dev server must not leave a thread in Working for hours, and a finished build should be acted on. |
| In Auto, every request cielR sends is shown to the user | cielR has its own automatic reviewer and asks only about an action the reviewer refused. Ciel's shared policy would otherwise approve those too. |
| cielR is not added to the text-generation fallback list | A failed title on another provider must not bill the user's cielR route without their choice. |
| The cielR providers are enabled by default | cielR is part of every Ciel install, so they are always a choice. |

## Open for Ash

Take the default until Ash answers.

1. **How the choices are labelled.** Default: "Claude (cielR)" and "ChatGPT (cielR)", next to the existing "Claude" and "Codex", each with a one-line description that says it runs without a sandbox.

## Rules

- **New code stays out of copied files**, except the 1 hook above and the closed lists that must name cielR. `packages/provider-cielr/` is Ciel's own code and is not covered by T3 Code's MIT notice. Orchestrator behavior does not change for any other harness.
- **Ash's live T3 Code and live Ciel stay untouched.** Never run a `t3` command. Test servers use a scratch data folder and a free port, as `docs/building.md` says.
- **Live turns spend Ash's plans.** Use the cheapest model of each route and short prompts.
- **The status check on the timer runs 1 command**, `cielr status --json --route <id>`, which only reads cielR's cache, with a 5 s limit. Call it with `--refresh` and a 60 s limit in 3 cases only: when the state is `uninitialized`, once and then at most every 5 minutes while the refresh fails, at most every 30 minutes while it is `signed_out`, and from the `refreshModels` hook.
- Heavy commands go through `agent-build`. Node runs as `vp env exec --node 26.13.1`.

## Phase A: the package

1. Create `packages/provider-cielr/` with the files listed in `reference/ciel-adapter.md`.
2. Write the flavor factory from that file's tables, and the drivers `cielrClaude` and `cielrChatgpt`.
3. `status.ts` turns the status document into Ciel's provider status: version, the route's state and message, its models with their effort levels and context windows, the default model, `usageLimits`, and all 4 runtime modes in `supportedRuntimeModes`. A missing field stays unknown. A document whose `name` is not `cielr` makes the provider unavailable with a message that another program named `cielr` was found.
4. `skills.ts` and `textGeneration.ts`. Ciel's default text generator does not change.
5. Name the drivers in every closed list. Start from the list in `reference/ciel-adapter.md`, then search the repo for how `codex`, `claudeAgent` and Grok are registered and add what the list missed.
6. Bundle cielR, per "Bundling" in `reference/ciel-adapter.md`: the lock file, the sync script, the build step and the binary resolver. Until harness phase 2 is done there is no real binary, so write and test them against a fake release folder.
7. Write a stub agent for tests: a script that answers Ciel with cielR's lines from a `reference/wire/` file, and answers `status` and `skills` with fixed documents. Tests use it as the provider's `binaryPath`.
8. Write a test driver for the checks the command line cannot make: a script that connects to a scratch server's websocket API and can answer an approval and a question, stop a turn, fork, roll back, compact, and change the runtime and interaction mode.
9. Start 1 session on the stub in a scratch server and find out which containment path Ciel takes for it, cgroup or polling (`reference/ciel-adapter.md`, "Containment cost").

Done when:

- The type check passes for the packages you touched.
- Unit tests pass for: the status document mapped to provider status for each of the 4 states and for a foreign `cielr`, each contract error class mapped as the table in `reference/ciel-adapter.md` says, the runtime-mode to cielR-mode mapping, a request shown to the user in Auto, a shell request shown to the user in plan mode under full access, the binary resolver's 4 sources in order, the sync script refusing a binary whose hash differs from the lock, a status document with another wire version, the model and effort selection calls including a refused model, and `launchArgs` with `--route` refused.
- A replay test, recorded against the stub agent, passes for each of `initialize`, `new-and-prompt`, `permission-granted`, `permission-always`, `auto-approved`, `auto-escalated`, `steer`, `fork-from-turn`, `question`, `todo`, `plan-mode`, `resume-missing` and `prompt-error`.
- With runtime mode Auto selected, a request the stub sends reaches the user and is not answered by Ciel's policy. This runs against a scratch server, not the replay harness, which sets policies production does not.
- A scratch Ciel server with no saved provider settings starts a thread on an cielR provider, with the stub as its binary. That proves the enabled-by-default lists.
- Ciel's own Claude and Codex providers behave as before: their unit tests pass unchanged.
- You reported the containment path to Ash.

## Phase B: a ChatGPT-route thread

Needs harness phase 2. Take that build into Ciel first: run the sync script with `--update`, so the lock names it. Run a scratch server as `docs/building.md` describes, with no `cielr` on `PATH` and no override, so the bundled binary is the one in use. Start threads with `--provider cielrChatgpt --model <id>` and drive the rest with the test driver.

Done when each of these works:

- The provider lists the models `cielr status --json --route chatgpt` prints, with the same default.
- **Approvals, as a table.** For each runtime mode (`approval-required`, `auto-accept-edits`, `auto`, `full-access`) and each of: an edit inside the workspace, an edit outside it, a shell command, a read outside the workspace. Record what Ciel did: asked, allowed or refused. Compare it with `docs/user/permission-modes.md`. Where a mode promises more than cielR enforces, write it in your report and in the provider's description. Do not hide it in the flavor.
- "Accept for this session" on an edit: the next edit does not ask.
- Auto: an ordinary build or test command runs with no prompt. A command that deletes files outside the workspace, and one that pushes to a remote, each reach the user with the reviewer's reason. Rejecting one lets the agent carry on without it.
- Plan mode: the agent edits nothing, a shell command asks also under full access, and the plan it hands back shows as a proposed plan when its turn ends.
- The agent asks 1 question and 3 questions at once, and Ciel shows question cards. The answers reach the agent.
- The agent's todo list shows in the thread.
- A message sent during a turn steers it, also one with an image. The turn ends once and the thread is not left running.
- Stop during a tool call ends the turn, the cielR process survives, and the next message works. Stop while an approval waits clears the approval card.
- The thread is released after 2 idle minutes: no cielR process is left. The next message resumes it with its history, and Ciel's instructions reach the model once in the thread's life, which the thread's token counts show.
- A fork from the newest message and a fork from an earlier message each continue with the full history up to that point, while the source's session is still open. The source still works afterwards. A fork into another worktree works.
- A rollback keeps the thread on the cielR provider.
- Compacting the thread shows Ciel's compaction card and the thread continues.
- The agent calls one of Ciel's listed tools, a tool it first had to find with `tool_search`, a scheduled task, a preview browser tool, and `delegate_task`, whose child thread runs and reports back.
- Starting from a Codex thread, switching to `cielrChatgpt` hands the thread off, and the cielR thread knows the earlier conversation. The same in the other direction, and from `cielrChatgpt` to `cielrClaude` once phase D is done.
- The composer's data lists the thread's skills and user commands, and a message that is `$<skill name>` uses the skill.
- A title, a commit message, a PR description and a review guide are generated through cielR when cielR is the selected text generator, at the effort Ciel selected.
- The thread shows token use per turn.
- Killing the cielR process during a turn fails the turn with a readable message, and the next message starts a new process. No child of the old process is left.
- A second server process that resumes a thread still held by the first gets a failed turn, and the thread's history is whole afterwards.
- With the ChatGPT route signed out in a scratch `CIELR_HOME`, the provider shows as signed out with the command to run. A thread made before the sign-out fails its next prompt with that message and keeps its history, and no new session is started for it.

And:

- Write what failed against the contract in `reference/ciel-requests.md`, and what you worked around in the flavor.

## Phase C: replay fixtures

1. Copy Ciel's Grok recorder for cielR, per "Replay fixtures" in `reference/ciel-adapter.md`.
2. Against the stub agent, record every top-level `.ndjson` exchange in `reference/wire/` that phase A did not cover. These are `permission-rejected`, `cancel`, `set-config-option`, `close-and-resume`, `fork`, `fork-failed`, `question-stop`, `compaction`, `repeated-instructions`, `background`, `background-wake`, `background-stop` and `background-wake-error`. The 4 background cases show whether Ciel's hooks can follow cielR's updates. Put what does not fit in `reference/ciel-requests.md`.
3. When harness phase 2 is done, record a turn with a tool call and an approval, and a turn with a steering prompt, from the real binary. Use Antigravity's `message_steering` scenario as the template for the second. Remove tokens, the MCP authorization header and home paths.

Done when:

- Every fixture passes in `CielrReplayFixtures.integration.test.ts`, with no network and no cielR binary.
- The `compaction` fixture shows the compaction from the update, not from the `/compact` text, for a compaction cielR started by itself, and Ciel resends its instructions after it.
- The `background` fixture shows: the turn ends while the command's row is still running, the row finishes on the late update, and 2 commands stay apart.
- The `background-wake` fixture shows: updates that arrive with no prompt open become a continuation run, a permission request inside it reaches the user, and a prompt sent during it is answered when it ends.
- A failed `session/resume` with `session_missing` starts a fresh session with Ciel's handoff, and a failed prompt of each other class starts none.
- The existing replay suites of the other 6 harnesses still pass.

## Phase D: the Claude route

Needs harness phase 3. Use `--provider cielrClaude --model <id>`.

Done when each check of phase B works on this provider, with Claude in place of ChatGPT and Ciel's Claude provider in place of Codex, and also:

- A message that is exactly `/clear` reaches the model as text. The thread keeps its history.
- A web search runs and shows as a tool card.
- With 3 threads that each finished a turn, 2 Claude Code processes stay warm and the third is gone 10 s later. After the 2 minute release no cielR and no Claude Code process is left.
- With Claude Code signed out in a scratch `claudeConfigDir`, the provider shows as signed out with the command to run.
- Ciel's session importer does not offer cielR's Claude threads, also forked ones.
- A fork from a message older than the thread's last compaction falls back to Ciel's handoff and says so.

When the harness finishes its phase 5, add the drivers `cielrAnthropic` and `cielrOpenai` with their key settings, and run their replay fixtures. A live check runs only if Ash gives a key.

## Phase E: background commands

Needs harness phase 6.

1. Set the background fields in the flavor from "Background commands" in `reference/ciel-adapter.md`, and pass `continuationRequests` from the driver.
2. Replace the stub-recorded background fixtures with recordings from the real binary.

Done when, on each route:

- A background command shows as running in the thread and as finished when it exits, also when it exits after the turn ended.
- The turn ends when the agent's answer ends, with the command still running.
- When the command ends later, the agent continues by itself, its answer mentions the result, and the thread shows that run as its own.
- A message the user sends while that run is going joins it.
- 2 background commands in one thread are shown apart.
- Stop during a turn leaves a background command running. Releasing the session ends it.
- On the Claude route, no Claude Code process is left 125 s after the turn while the command keeps running, and one is started again when the command ends.

## Phase F: rollback through a fork

Needs harness phase 0 only, for the wire cases. Do it any time after phase A.

1. Add the hook "One hook in the shared adapter" describes in `reference/ciel-adapter.md`, as an optional flavor field that cielR's flavor sets.
2. Record it in `docs/orchestrator.md` as an intended difference from T3 Code, with the reason.

Done when:

- A replay fixture shows a rollback to an earlier turn sending `session/fork` with that turn's id, and the thread continuing in the fork.
- A replay fixture shows a failed fork leaving the old session in use and the rollback finishing on today's path.
- A flavor without the field behaves as before: the Grok and Antigravity replay suites pass unchanged.
- Live, after phases B and D: a rollback on each route keeps the earlier turns in the model's history, and a second rollback of the same thread works.

## Phase G: measure, document, land

1. **Measure.** In one scratch server, for each of `claudeAgent`, `codex`, `cielrClaude` and `cielrChatgpt`, with the same model and effort per pair, run these cases 5 times each: a first message on a new thread, a second message right after, a message 45 s after a turn, a message 90 s after a turn, a message after the 2 minute release, a turn with 2 file reads and a shell command, and 5 threads idle at once after one turn each. Record for each:
   - PSS and private memory of the provider's whole process tree: at its peak during the turn, 10 s, 45 s and 125 s after it, and after release (from `/proc/<pid>/smaps_rollup`, summed over the tree). On Ash's server the native Claude provider's Claude Code runs in a systemd scope outside Ciel's process tree, so find it by its command line and count it.
   - CPU seconds and voluntary context switches of that tree over the 2 minutes after the turn.
   - The growth of the Ciel server's own private memory and CPU time.
   - The time from sending the message to the provider's first request, to the first streamed text, and from a tool's end to the next streamed text.
   - The input tokens and cached tokens of each request.
   Report the median and the worst of the 5. This table is the comparison Ash wants: it shows what the user gains or gives up by choosing cielR over a native harness.
2. **Docs, in the same change:**
   - `docs/harnesses.md`: cielR in the table with its routes, a note that its package is Ciel's own code and that its binary is built in cielR's repo and bundled by Ciel's build, and a build-order line.
   - `AGENTS.md`: change "the 6 supported harnesses" on the `docs/harnesses.md` line to 7.
   - `docs/vision.md`: under the requirements Ash set for the design, add 2 lines. The user chooses per thread between an agent's native harness and cielR, and both stay available. The client tells the server when the user starts typing in a thread, so cielR can prewarm (the `_cielr/prewarm` notification in the contract).
   - `docs/orchestrator.md`: the hook.
   - `docs/stack.md`: one row for the Rust harness: bundled with Ciel, source in its own repo, and how the lock file pins it.
   - `docs/building.md`: how to take a new cielR version with the sync script.
   - `docs/user/permission-modes.md`: what each mode does on cielR, that Auto uses cielR's reviewer and sends what it refuses to the user, and that cielR has no sandbox.
   - `docs/building.md`: live harness tests may use cielR, since it runs on the 2 accounts Ash has.
   - `docs/windows-test.md`: the live checks for cielR on Windows, with `dist/cielr.exe`.
3. **Land** it the way `docs/building.md` says: review, feature tests, then a pull request. Use Ash's `file-pr` skill for the pull request.

Done when:

- Ciel's checks pass, run by the orchestrator as `docs/building.md` describes.
- A packaged server from `build-exe`, run on a machine path with no `cielr` on `PATH`, starts a cielR thread from its bundled binary. The same check for `win32-x64` is in the Windows test.
- The pull request is open and its description has the measurement table.
- Every entry in `reference/ciel-requests.md` has an answer in `reference/contract.md`, or is listed as open in your report.

## Final report to Ash

- The measurement table.
- The approvals table from phase B, with every place a runtime mode promises more than cielR enforces.
- The features of Ciel's native harnesses that an cielR thread still lacks, from "Features" in the contract plus anything you found.
- Which checks ran live and which only as replay.
- Each open item that came up, and what you did.
