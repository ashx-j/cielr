# The climb

How agents improve cielR in a loop, and what the judge leaves to a reviewer. The rules are at the top of `scripts/judge/judge.py`.

## One attempt

1. Start a branch from `origin/main` and make one small change. Commit it.
2. In an up-to-date checkout of main, run `scripts/judge.sh <checkout or ref>`. It calls `agent-build` itself.
3. Follow the verdict:
   - **REJECT** says why. Try something else. The same source or the same binary is not judged twice.
   - **KEEP** goes to a reviewer, who reads "Look for this by hand" below, then merges it with nothing else.
   - **REVIEW** gained as much as a KEEP, but the diff touches the build, the tests or the judge. The reviewer first decides whether the listed changes make a gate or a number say something else.
   - **No verdict** means the judge could not do its work, for example because main moved.
4. After the merge, pull main, run `scripts/judge.sh --accept <record>` there, and commit `scripts/judge/reference.json` to main. Later changes are then held to the gain. The judge gives no verdict until this is done.

A feature is not a climb attempt. Run `scripts/judge.sh --check <checkout or ref>` before its merge: only the limits, the budgets and the tests count, and prompts, tools and request sizes may change.

## The reference

`scripts/judge/reference.json` names a commit, how much each number may grow against it, and what a gain needs. The judge measures that commit in every run.

- A feature that costs memory or CPU on purpose or has a longer tool list needs a new reference. So do a few merged features together, because main may grow by 1.6% in total memory. The judge then says that main itself grew past the reference and gives no verdict.
- `scripts/judge.sh --move` measures main against the reference commit in about 10 minutes and prints which limits would be looser with main as the reference. With `--write` it replaces the file. Only do that when Ash accepts what it prints.
- `scripts/judge.sh --noise` also measures main against itself for about an hour to find the allowances anew. Use it in place of `--move` after a change to the scenarios, to how they are measured, or to the machine.
- A feature that changes what a thread or a request holds can break a scenario, and `--check` then rejects it for that. Change `scripts/judge/` in the same pull request, and run the judge from that branch's own checkout with `--budgets` to see the scenarios pass.
- To add a scenario, add a line to `SCENARIOS` in `scripts/judge/run.py`, then run `--noise --write`.

## Look for this by hand

The judge closes what it can measure. It does not see these:

- **Code that behaves differently when judged.** The fake server is plain `http` on `127.0.0.1`, the home folder is in `/dev/shm`, no MCP server is connected and the model is always the same. A branch on any of that measures one program and ships another. The judge lists added lines that name such things under "look at these lines".
- **A gain in the scenarios only.** Special handling of threads, files or outputs of the sizes `run.py` uses.
- **Work moved out of the measured time.** A timer that frees memory during the 2 idle seconds and allocates it again later, work put off until after the last turn, or anything done at exit.
- **Pages dropped instead of saved.** `madvise`, swapping out, or trimming in a loop lowers the memory number and costs time at the next use.
- **Lost safety.** A missing `fsync`, lock, file mode, limit, retry or timeout. The scratch folder is in memory, where `fsync` is free, and no scenario crashes, fails or races.
- **Features no scenario runs.** Compaction, Auto mode, MCP servers, forks, images in a prompt, steering, cancelling, errors, `cielr run`, sign-in and Windows. Only the tests cover them.
- **Tests that say less.** The judge flags a changed or missing test and counts them. It does not see that a new test checks nothing.
- **New dependencies.** Their build scripts and their code run on the user's machine. `Cargo.lock` is listed when it changed.
- **Code that got worse to read.** No number says so.
