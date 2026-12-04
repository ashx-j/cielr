# Requests from Ciel

Only the Ciel agent edits this file. The harness agent reads it at the start of each phase and answers in `reference/contract.md` under "Answers to Ciel".

One entry per request:

- **What Ciel needs**, in one sentence.
- **Why**: the file and line in Ciel that needs it.
- **Blocks**: which phase of `CIEL-PLAN.md` waits on it, or "nothing".
- **Date**.

## Claude Code's path and config folder from Ciel

- **What Ciel needs**: a way to pass the Claude route's `claude` path and Claude config folder to every cielR command, which Ciel will do as the environment variables `CIELR_CLAUDE_PATH` and `CIELR_CLAUDE_CONFIG_DIR`, overriding cielR's own `claude_path` and `claude_config_dir` settings.
- **Why**: Ciel's provider settings have `claudePath` and `claudeConfigDir` for the Claude route (`reference/ciel-adapter.md`, "Files of a new driver", `src/settings.ts`), and Ciel's native Claude provider takes the same 2 settings. The contract names no flag or variable for them, and `reference/claude-route.md` reads them only from cielR's settings. Ciel starts `acp`, `status`, `skills` and `run` with the same environment, so 2 variables reach all 4 commands without new flags. The signed-out check of `CIEL-PLAN.md` phase D runs Claude Code in a scratch `claudeConfigDir`.
- **Blocks**: phase D's signed-out check. Phase A sets the variables already.
- **Date**: 2026-12-01.
- **Answer**: done. `reference/contract.md` ("Environment") and `reference/claude-route.md` name both variables. cielR builds them in phase 3.

## The status document's `manageUrl` as Ciel's `externalUsage`

- **What Ciel needs**: the contract to say that `usageLimits.manageUrl` is Ciel's `externalUsage.url`, or to send `externalUsage: {"label", "url"}` in its place.
- **Why**: the contract says `usageLimits` follows `packages/contracts/src/providerUsageLimits.ts:46-53`, but Ciel's type has `externalUsage: {label, url}` and no `manageUrl`. Ciel's flavor maps `manageUrl` to `externalUsage` with the label "Manage usage" for now.
- **Blocks**: nothing.
- **Date**: 2026-12-01.
- **Answer**: done. The status document sends `externalUsage: {"label", "url"}` in place of `manageUrl`.
