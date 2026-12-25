# The climb

How agents improve cielR in a loop, and what the judge leaves to a reviewer. The rules are at the top of `scripts/judge/judge.py`, and `scripts/judge.sh` lists the commands.

## Before the first attempt

1. Pull main and run `scripts/judge.sh --noise 20 --write` when the machine has a free night. It measures main against itself 20 times, about 12 minutes each plus waiting for other builds, and saves after each one. Commit `scripts/judge/reference.json`.
2. Read the replay it prints: how often main against itself is a KEEP, and how often a planted gain of 2 or 3% is. 20 measurements make only 10 independent verdicts, so a rare false KEEP stays unseen. `--replay <record>...` prints it again, also over several records of the same commit.

## One attempt

1. Start a branch from `origin/main` and make one small change. Commit it.
2. In an up-to-date checkout of main, run `scripts/judge.sh <checkout or ref>`. It calls `agent-build` itself. Without waiting for other builds, a rejected attempt takes about 13 minutes and a kept one about 45, so start it in the background.
3. Follow the verdict:
   - **REJECT** says why. Try something else. The same source or the same binary is not judged twice.
   - **KEEP** goes to a reviewer, who reads "Look for this by hand" below, then merges it with nothing else.
   - **REVIEW** gained as much as a KEEP, but the diff touches tests, files that tests read, `src/limits.rs`, a dependency or the judge. The reviewer first decides whether the listed changes make a gate say something else or cost something no number shows.
   - **REVIEW FIRST** means the diff changes how cielR is built, and nothing of it ran. Someone reads those lines, then runs the judge again with `--reviewed`.
   - **No verdict** means the judge could not do its work, for example because main moved or the machine was too busy.
4. Merge it before anything else lands on main. Then pull main, run `scripts/judge.sh --accept <record>` there, and commit `scripts/judge/reference.json` to main. Later changes are then held to the gain. The judge gives no verdict until this is done.

A feature is not a climb attempt. Run `scripts/judge.sh --check <checkout or ref>` before its merge: only the limits, the budgets and the tests count, and prompts, tools, results and request sizes may change.

## The reference

`scripts/judge/reference.json` names a commit, how much each number may grow against it, and what a gain needs. The judge measures that commit in every run.

- A feature that costs memory or CPU on purpose needs a new reference. So do a few merged features together, because main may grow by 1.6% in total memory. The judge then says that main itself grew past the reference and gives no verdict.
- `scripts/judge.sh --move` measures main against the reference commit in about 10 minutes and prints which limits would be looser with main as the reference. With `--write` it replaces the file. Only do that when Ash accepts what it prints.
- After a change to the scenarios, to how they are measured, or to the machine, use `--noise` in place of `--move`. It finds the allowances anew.
- A time may grow by 25%, whatever its noise. When a measurement is too noisy to say, the judge measures as much again, and then gives no verdict.
- A gain in CPU alone is kept only when the measured memory did not grow at all, so about half of such changes with equal memory are rejected by chance.
- A feature that changes what a thread or a request holds can break a scenario, and `--check` then rejects it for that. Change `scripts/judge/` in the same pull request, and run the judge from that branch's own checkout with `--budgets` to see the scenarios pass.
- To add a scenario, add a line to `SCENARIOS` in `scripts/judge/run.py`, then run `--noise --write`.

## Look for this by hand

The judge closes what it can measure. It does not see these:

- **Code that behaves differently when judged.** The fake server is plain `http` on `127.0.0.1`, the home folder is in `/dev/shm`, no MCP server is connected and the model is always the same. A branch on any of that measures one program and ships another. The judge lists added lines that name such things under "look at these lines".
- **Reads from the page cache.** cielR reads a log and images without another thread only on a disk, on Linux from 6.5 on (`src/cached.rs`). In `/dev/shm`, or on an older kernel, every read goes to the blocking pool, so the judge measures only that. On a disk with Linux 7.0, a long thread takes 3 to 5% less CPU with these reads than with the pool alone. Measure a change of them with the home on a disk and a log of 30 MB too: a look at the page cache that grows with the log made a request of that size cost 55 ms of CPU, against 22 ms now.
- **A gain in the scenarios only.** Special handling of threads, files or outputs of the sizes `run.py` uses.
- **Work moved out of the measured time.** A timer that frees memory during the 2 idle seconds and allocates it again later, or work put off until after the last turn.
- **Pages dropped instead of saved.** `madvise`, swapping out, or trimming in a loop lowers the memory number and costs time at the next use.
- **Lost safety.** A missing `fsync`, lock, file mode, limit, retry or timeout. The scratch folder is in memory, where `fsync` is free, and no scenario crashes, fails or races.
- **Features no scenario runs.** Compaction, Auto mode, MCP servers, forks, images in a prompt, steering, cancelling, errors, the Claude route and the API key routes, `cielr run`, sign-in and Windows. Only the tests cover them.
- **Tests that say less.** The judge flags changed test code and counts the tests that pass. It does not see that a new test checks nothing.
- **New dependencies.** Their build scripts and their code run on the user's machine. A changed `Cargo.toml` or `Cargo.lock` is always REVIEW. Look for a feature that a dependency lost.
- **Code that got worse to read.** No number says so.

## Open

- **CPU use while idle.** The 60 s checks count voluntary context switches. A thread that is busy without ever giving up the processor, or threads that start and end between 2 looks, count as none. The CPU number of the runs sees them for the 2 idle seconds of each.
- **Output without end.** Nothing limits a candidate's build log, its ACP messages or its files until the time limit of the step stops it.
