# Measuring an allocator for cielR

Scratch tools of the allocator pull request. Delete this folder before the merge. They need no account and send nothing to a provider: `run.py`, `chatgpt.py` and `tree.py` are copies of an early version of the judge's fake Ciel and fake Responses server.

1. Make 2 worktrees of `t3/build-cielr-judge` (`7d411ed` for the numbers in the pull request), because only that branch has the `fake-endpoint` feature. Put the change into one of them: `git diff origin/main...t3/musl-allocator-memory -- .cargo scripts/zig-cc src | git apply -3`.
2. `agent-build scripts/allocator/build.sh <worktree> <name> <out>` for each. Check the link with `nm -S <out>/<name>.sym | grep -wE 'memcpy|__malloc_alloc_meta'`. `memcpy` has to be 0x15f bytes long.
3. `agent-build python3 scripts/allocator/rounds.py 6 full.jsonl empty,greps,long,many <out>/main <out>/new` for memory, where each run idles 13 s. `SETTLE=0.5` before `python3`, 20 rounds and `empty,greps,long` for CPU.
4. `table.py full.jsonl` prints medians with their range. `diff.py full.jsonl main` prints the change per round, as median and middle half.
5. The judge's scenarios: `agent-build python3 -B <judge worktree>/scripts/judge/measure.py '{"binaries": ["<out>/main", "<out>/new"], "rounds": 10, "seed": "alloc1"}' > judge.json`, then `python3 -B judged.py judge.json <judge worktree>/scripts/judge`.
6. `python3 stress.py <out>/new 30` runs real processes with greps, MCP, compactions, cancels, resumes and forks, and checks every request's history and tool results. It fails on the first damaged text. It uses little CPU, so it runs outside `agent-build`.
7. `trace.py <out>/new greps strace -f -c -o calls.txt` counts system calls. `torture.rs` checks an allocator on many threads: `torture <seconds> <threads> <busy percent>`.
