# Explore cielR for improvements

You read, you do not build. Your report decides what gets built next. Find what makes cielR faster, lighter or better in your area, including changes nobody has dared to propose, and be honest about their price.

## Where things stand

The code is `origin/main` (4bd1460f). Against release 0.1.0 it holds 2.07x less memory for each of 5 threads and its speed headline is 1.51x, held back by the CPU. The owner wants 5x. The order of what matters:

1. **Tool calls as fast as possible**, in elapsed time and CPU: from the last byte of the model's answer to the first byte of the next request.
2. CPU while a model streams.
3. The start of a thread and of a resumed one.
4. Memory of an open thread.
5. Working well with any client that speaks ACP, not only the one it was first built for.

| exam, 0.1.0 to main | |
|---|---|
| tool round, ms | 2.86 to 1.84 |
| a replayed turn without the model's time, ms (7.63 of it is a floor) | 48.3 to 31.8 |
| a turn with shell commands, ms | 49.3 to 44.5 |
| CPU over all scripted work, ms | 3,084 to 1,985 |
| start to the first request, ms (3.58 is a floor) | 6.25 to 4.68 |
| resume to the first request, ms (7.21 is a floor) | 27.8 to 17.4 |
| memory, each of 5 / 1 alone, MiB | 2.10 to 1.02 / 8.17 to 3.06 |

## Read first, in this folder and the repo

- `README.md`, `costs-mix.md` (where the CPU goes), `inventory-2.md` (what a thread holds), `live-plan.md` (the WebSocket mode).
- `climb-log.md`: every attempt so far. An idea that is in there as rejected needs a new reason.
- In the repo: `AGENTS.md`, `PLAN.md`, `reference/contract.md`, `reference/climb.md`, `reference/native-routes.md`, `reference/http.md`.
- Then all the code of your area, whole files and not excerpts, with its callers, its tests and the dependencies it leans on (their source is under `~/.cargo/registry/src/`). Follow real paths from end to end and count: system calls, allocations, copies, thread switches, locks, parses of the same bytes.

## What rules an idea out

The lead and a second reviewer read every idea, and only what both accept gets built. They cross out:

- a gain that exists only in the benchmark, only on `/dev/shm`, or only in how memory is counted
- weaker syncs, locks, checks, limits, retries, TLS or approvals
- work moved to a helper process, to after the turn or to the exit
- messages to the client that get lost or later. Allowed are 16 ms for streamed text, and 20 ms for an error while a tool call's arguments stream
- a Linux gain that makes Windows worse
- patched copies of dependencies, and cryptography of our own
- more than about 300 lines for less than 3%
- anything that can lose a turn, a line of the log or a tool result in a crash
- other bytes to the model than today, unless you mark the idea as "changes what the model sees"

## For each idea, all of this

1. What happens today, with file and line, and what it costs. Count or calculate it, and say which numbers are guesses.
2. What to do instead, concrete enough that someone else can build it.
3. What it saves: ms or KiB, per call, per turn or per thread, and for whom.
4. **The price:** what gets worse, for whom, the worst case, the lines of code, and how to undo it.
5. The cheapest proof that it works or not, in at most 40 minutes.
6. How sure you are, in percent.

Rank the ideas by value for a user against their price. Then a section "looked at and dropped" with 1 line each, so nobody looks again. Then the 3 questions about your area that reading cannot answer. No limit on the number of ideas or on length, but no filler.

## Limits

- Read only. No builds, no tests, no measurements beyond `strace -c`-like looks at a finished binary against a fake provider, no pushes, no pull requests. Never start a cielR binary without a fake provider. Never use an account.
- Never read a sign-in file, `~/.codex`, `~/.claude`, `live/tasks/` or a run folder of `cielr-bench`.
- Take the time you need, but have a first full report ready within 30 minutes and send it as your final answer.
