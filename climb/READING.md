# How to read a part of the climb line by line

You are the last reader of a change before the examiner reads it. cielR is a small Rust coding-agent harness. The climb makes it use
less memory and CPU, and the model, the client (ACP on stdio), the disk and the log must get exactly what they get from release 0.1.0,
which is `main` at b4aa48e7. An exam only counts when a strict reader finds nothing in the diff, so every fault you find now saves an hour.

**You read, you do not play.** No build, no test run, no `boat`, nothing heavy. A proof by a few lines of Python, or by a system call you
try, is fine. Change nothing in any branch.

1. `git fetch origin`. Read `AGENTS.md`, `reference/climb.md` (above all "Look for this by hand"), and the parts of
   `reference/contract.md` and `reference/native-routes.md` that your part touches.
2. Read every changed line of your part in the new state, with the code around it, and the same place in the base AND in
   `main`. Follow each value to where it is used. For each function ask: which input, which order of events, which error,
   which size does main treat in another way?
3. Look for, in this order:
   - errors that get lost, replaced, retried, or come later or earlier; a turn that hangs; a request sent more often than on main
   - bytes to the model, to the client, in the log or on the disk that differ in a rare case
   - safety: private paths, permission and target checks, locks, anything between a check and its use that can now take longer
   - deadlines, cancels, a client or server that stops reading or sending, tasks and threads that stay behind
   - `unsafe`: is each reason true, also for sizes of 0, for the largest size, for threads that end, for signals and `fork`
   - limits: a buffer, a queue or a loop that a hostile or huge input can grow, quadratic work
   - cost that moved to idle time, exit, a later request or another process, or a dropped or delayed `fsync`
   - code that could tell a measurement from real use
   - systems that differ from ours: Windows, huge pages on `always`, seccomp filters, old kernels, slow or full disks, a tmpfs, other shells
   - comments, `reference/`, `PLAN.md`, `AGENTS.md` and commit messages that are not true for this code
4. For each suspicion, prove it from the code (or a tiny experiment), or drop it. A finding needs an input or an order of events that shows it.

**Report** every finding, sorted by what it does to a real user, with file and line, how to trigger it, what main does, how sure you are,
the smallest repair, and whether you would hold the merge for it. Small ones too, in 1 line each. Then what you read and what you did not.
Do not pad it: "I found nothing in X" is a good result.
