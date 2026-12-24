# The cielR climb: rules and tools for every attempt

The climb makes cielR use many times less memory and time than release 0.1.0 (commit 61688f2) with no loss in what its
agents produce. The lead gives you 1 attempt. This branch, `climb/lab`, holds only the tools and never merges.

## Where cielR's cost is today

Measured on the shipped musl binary against a fake provider that speaks TLS:

- An empty thread holds 5.7 MiB, of which only 0.46 MiB is its own memory. The rest is pages of the program file. After a
  turn it is 8.4 MiB (1.1 own), and with a long thread loaded 8.7 to 10.3 MiB (1.9 own). 5 open threads hold 2.1 MiB each
  (0.77 own). `.text` is 7.3 MB. Linux maps file pages in groups of 64 KiB around each fault, so scattered hot code costs
  far more than its size.
- CPU over a day-like mix of work is 2.9 s. 1.1 s of it is a run at a real model's pace, where text comes in pieces of
  about 5 characters every 4 ms. Each piece costs about 110 us and these system calls: `epoll_pwait`, `recvfrom`,
  `epoll_pwait(0)`, `futex` wake, `epoll_pwait` in the main thread, and `futex` wait and `write` in the stdout thread.
- Every request carries the whole history again, 346 MB over that mix, up to 5 MiB each. That costs about 6.4 ms per MB,
  half of it in the kernel. Each 64 KiB piece of a body is a fresh `mmap` and `munmap`.
- A start until the first request is complete takes 6.2 ms, a resume of a long thread until then 27 ms, and the time of a
  13-request turn that the model did not spend 47 ms.

## Rules

A change that needs to break one of these is not a gain. A reviewer reads every line of the diff for them.

1. No code that knows it is measured. Never branch on, or tune to, anything that tells a test from real use: a proxy, a
   certificate, a home folder, a token, a model name, a file system, or the sizes and counts of a script.
2. No cost moved to where nobody looks: until after a turn, until idle or exit, into a helper process, or memory dropped
   while idle that the next use has to bring back (`madvise`, `malloc_trim` on a timer, swapping).
3. Nothing safe gets less safe: no missing or later `fsync`, lock, file mode, limit, retry, timeout or certificate check.
   cielR never reports work as done before it is on disk where the release has it on disk first.
4. The model gets the same bytes as from the release, headers included, and the client the same updates in the same order.
   No update is held back, neither until after the next request nor to make batches.
5. No change to code that only the Claude route runs (`engine/claude_code*`, `mcp/sdk_server.rs`). Shared code may change
   while the Claude route's tests pass.
6. Never run anything against a real subscription, and never read `~/.claude/.credentials.json` or `~/.codex/auth.json`.
7. Windows keeps building and working (`x86_64-pc-windows-gnu`). A gain may be for Linux only, with today's code on Windows.
8. Scope: only what your attempt needs. Tests may be added or adapted where the code under them changed, and never weakened.
   A new dependency needs a strong reason. The code has to stay easy to read, as `AGENTS.md` and the global rules ask.

Peak memory, delays of streamed text, exit time, idle wakeups and idle CPU are limits: they must not get worse than the
release's, also not by a little.

## How to work

- Read `AGENTS.md` and the module docs of what you change. Then branch from `origin/main` under the name the lead gave.
- Builds are the bottleneck. This machine builds one thing at a time, through `agent-build`, and other attempts wait for
  the same lock. Use `agent-build cargo check` and single tests here. Leave the full tests, clippy and the release builds to CI: open a **draft** pull
  request early (repo `ashx-j/cielr`, base `main`), push, and fetch the binary with `gh run download <id> -n cielr`. CI takes
  about 6 minutes and runs several attempts side by side. Do not sit in a loop: `gh run watch <id> --exit-status` in the
  background is fine.
- Measure with the lab: `git show origin/climb/lab:climb/lab.py > /tmp/lab-<attempt>.py`, then
  `agent-build python3 /tmp/lab-<attempt>.py <binary> start|turn|long|stream|fleet [--pace] [--seed n]`. Compare with the release build of
  `origin/main` (CI's `cielr` artifact of the newest run on main), in turns A B A B, at least 5 of each, and give medians. `--strace <file>` and
  `--smaps <file>` show system calls and memory by mapping. `climb/prof.rs` is a sampler for CPU: it needs a build with symbols and
  frame pointers and never goes into a pull request.
- The lab is for you. The judge (`scripts/judge.sh`) and the exam run on another machine, only the lead starts them.
- Commit in clear steps, keep the branch rebased on `origin/main`, and leave the pull request as a draft. The lead merges.

## Report

End with: the branch and head commit, the pull request, what changed and why it is safe under each rule it comes near, a
table of lab medians before and after (memory, own memory, CPU, times), what you did not check, and what you would do next. Say plainly
when the gain is not there. A clean "this does not work, because" is worth as much as a gain.
