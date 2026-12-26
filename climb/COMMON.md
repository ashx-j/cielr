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
- **GitHub builds, tests and measures. The laptops do not.** homeserver reached a load of 65 with its swap full, and 26 builds
  waited in 1 queue. The repo is public, so its runners cost nothing and many run at once. On a laptop run only
  `nice -n 19 ionice -c 3 agent-build cargo check`, 1 at a time and only when it saves you a push. Everything else goes to the
  runners: tests, clippy, `--all-targets`, release and LTO builds, measuring, fuzzing, Miri, callgrind and stress runs.
- **When GitHub's queue is long, the laptops may play finished binaries.** Not build, only play: `limits.py`, `ab.py`, `lab.py`, a
  repeated test. `differ.py` needs user namespaces, which these laptops forbid. Leave that setting alone, it protects Ash's machines. 1 command at a time through `nice -n 5 agent-build`, at most 20 minutes each, and memory below 2 GB. On
  thinkpad2 look first whether `~/.cache/cielr-climb/EXAM` exists: then an exam or the judge runs, and nothing else may.
  Cancel your runs in GitHub's queue that a newer head made useless.
- Never `pkill` or `killall` by a pattern: 2 agents ended other agents' work with it. Kill by process id, only what you started.
- Scan no large folders (`du`, `find` or `grep` over `/`, `/home`, `/tmp` or other worktrees), and keep 1 `target` folder per
  agent. Delete the ones you no longer need in your own worktree and scratchpad.
- **NO SANDBOX ANY MORE.** Ash stopped them on 25 Dec, 11:25 UTC, and keeps the rest of the time. Never run `boat resume`, `boat extend`,
  `boat new` or `boat exec`. Build and play on GitHub's runners, or with `agent-build` on homeserver, 1 thing at a time (on thinkpad2 only
  while no EXAM file exists). Everything below about sandboxes is history.
- **2 Boat sandboxes build fast and count exactly.** `bx_skbenmcz` is a cloud machine with 4 cores that all agents share, reached
  with the `boat` command from both laptops (skill `boat`). A release build from nothing takes 2 minutes there. Use it for
  builds, tests and clippy while you work, and for hardware counters, which nothing else we have allows:
  ```
  B=bx_skbenmcz; boat extend $B --hours 2                     # with every use, or it stops
  boat push $B . --to /home/user/w/<attempt>                  # your worktree, also what is not committed
  boat exec $B --timeout 0 --cwd w/<attempt> -- bash -lc 'export PATH=$HOME/.local/bin:/usr/local/cargo/bin:$PATH; agent-build cargo build --release --target x86_64-unknown-linux-musl'
  boat exec $B --timeout 0 -- bash -lc 'cd ~/lab && git pull -q; agent-build python3 climb/boat/count.py 8 "turn+turns=5 long stream" main=/tmp/main new=$HOME/w/<attempt>/target/x86_64-unknown-linux-musl/release/cielr'
  ```
  `count.py` compares instructions, cycles, TLB and cache misses and page faults. Instructions repeat within 0.3%, so it shows
  gains that the runners' times cannot. Everything heavy there goes through its own `agent-build`, which runs 3 commands at once.
  **Measure on the second sandbox, `bx_dvcfsmx6`.** It builds nothing and runs 2 commands at a time, each on a core of its own (`LAB_CPU`, which lab.py reads), so its cycles are quiet too. A play that only looks at memory or page faults needs no quiet machine: run it on the first sandbox without `agent-build`. Copy
  the finished binary there: `boat scp bx_skbenmcz:w/<attempt>/... ./new && boat scp ./new bx_dvcfsmx6:w/<attempt>/new`.
  Keep a measurement under 10 minutes, because others wait. On both, stay in `~/w/<attempt>` and delete its `target` when you are done. The account is a trial with 25 hours in total: start no sandbox of
  your own, pass no secret or token into it, use no model from it, and never buy anything.
- **Keep the sandboxes' disks empty.** They have 79 GB for all agents, and Boat writes to Ash when they fill up. `agent-build` starts
  nothing there while the disk is over 75% full. Delete a `target` as soon as you stop building with it, also between 2 pieces of
  work, keep at most 20 plays of a run (`--keep`), and leave nothing in `/tmp`.
- Open a **draft** pull request early (repo `ashx-j/cielr`, base `main`) and push. CI runs clippy and all tests and builds the
  release binary as the artifact `cielr` in about 6 minutes. For a build with symbols, a nightly tool, Miri or a long fuzz
  run, push a branch `climb/<attempt>-lab` that holds a workflow of your own, and delete it when you are done.
- Measure on the runners: `git show origin/climb/lab:climb/ci/run.sh > /tmp/run-<attempt>.sh`, then
  `bash /tmp/run-<attempt>.sh ab <attempt> "main=51241728392 new=<your CI run>" "start turn turn+pace long stream fleet" 10`.
  It plays climb/lab.py on 3 runners, in turns, prints medians and the change with its spread, and leaves the raw results in a
  folder. Keep it as a background command, so that you get woken. Several of them can run at once. 51241728392 is main at 61688f2.
- `ab`'s last line, "in the exam's mix", ranks ideas: total CPU with the exam's shares (`long` 55%, `turn+pace` 35%), and start, turn and resume above what a bare client
  needs. The smallest of the 4 is the headline. Never tune for it. It needs `start turn turn+pace long fleet`, and most pieces of the paced turn are tool arguments, not text.
  It reads too high. For d17b39ec and 05237c08: CPU 1.20 and 1.20 (exam 1.16, 1.13), start 1.21, 1.22 (1.15, 1.10), turn 1.21, 1.26 (1.18, 1.18), resume 1.42, 1.38 (1.16, 1.20).
- Show every idea about streamed answers also in the scene `recorded`, which replays the packets of the real provider. It sends bursts of 1 to 10
  reads about every 320 ms with about 5 events in each read, while `+pace` sends 1 event every 5 ms. A nap that saved 14% there would save almost nothing here.
- Compare behavior with main: `bash /tmp/run-<attempt>.sh differ <attempt> "main=51241728392 new=<your CI run>" 25` plays
  climb/differ.py on 3 runners with 25 random seeds each. It prints every difference with its seed and case. To see one again, give
  the seeds and the case after it: `... 25 'steer,mcp*'`, or run `python3 climb/differ.py <main> <new> --only steer --seed 20` once.
- Check the limits before you call a head finished: `bash /tmp/run-<attempt>.sh limits <attempt> "main=51241728392 new=<your CI run>"`
  plays climb/limits.py on 3 runners and names every number that is worse than the exam tolerates: peaks, delays of text, idle,
  what comes back after it, exit, the network, the disk and leftovers. Repair each "worse" first, and add up what is "a bit" more.
- CI skips the Claude route's tests, because it has no Claude Code. `bash /tmp/run-<attempt>.sh claude <attempt> <full commit id>`
  runs all tests with it on a runner. Do that once when you change shared code.
- An idea about `ls`, `find` or `grep` shows in the scene `search`, a project with a `.git`, GitHub's `.gitignore` for Node, nested ones and
  a `~/.gitconfig`. The others search a plain folder, where none of that costs anything. `python3 climb/samesearch.py <old> <new> <folder>...`
  then compares what both binaries answer to random searches in real folders.
- An idea about tool calls: `bash /tmp/run-<attempt>.sh tools <attempt> "main=<CI run>:<commit> new=<CI run>:<commit>" [read,edit]` plays
  1 and 4 calls of each tool in 3 real folders, warm and cold. It prints time, CPU, system calls, switches and faults of a call, and which
  step takes the time. `climb/folders.sh <where>` makes the folders, for other scripts too. The steps come from slower traced plays, so
  take only their shares. Runners differ in their disks and in how fast they wake a thread, so compare binaries within 1 table.
- For a single look, `python3 climb/lab.py <binary> start|turn|long|stream|fleet [--real] [--far] [--pace] [--seed n]` also runs on a laptop, once.
  `--strace <file>` and `--smaps <file>` show system calls and memory by mapping. `climb/prof.rs` is a sampler for CPU: it
  needs a build with symbols and frame pointers and never goes into a pull request.
- GitHub gives us 20 runners at once for everybody, and 224 jobs once waited for them. Start a run when it answers a question
  you have now: 1 `ab` and 1 `differ` for a finished head, not for every commit, and not a second one while the first waits.
  Cancel what you no longer need (`gh run cancel <id>`). A run that shows up as cancelled was cut by the lead: start it again
  once if you still need it. A workflow of your own uses at most 3 jobs.
- All agents and T3 share 5,000 calls to GitHub's API per hour, and we have used them up once. Wait for CI with
  `gh run watch <id> --exit-status --interval 120` as a background command, never with a shorter interval or a loop of your own, and never end your turn with
  nothing left that wakes you.
- The lab is for you. The judge (`scripts/judge.sh`) and the exam run on another machine, only the lead starts them.
- Commit in clear steps, keep the branch rebased on `origin/main`, and leave the pull request as a draft. The lead merges.

## Report

End with: the branch and head commit, the pull request, what changed and why it is safe under each rule it comes near, a
table of lab medians before and after (memory, own memory, CPU, times), what you did not check, and what you would do next. Say plainly
when the gain is not there. A clean "this does not work, because" is worth as much as a gain.
